use super::{district, lane_measure};
use crate::core::{
    utils::{fmt_g, py_round},
    BuildMode, Error, Json, JsonExt, Result,
};
use crate::geometry::{
    bus_layout::BusState,
    solver::{self, Assembler, SolveRequest, Step},
    templates::{
        base::Layout,
        biolab::{self, Biolabs},
        chemical::{ChemicalCell, FluidGate, DEFAULT_CRACK_GATE_THRESHOLD},
        fluids::{PUMP, PUMP_KW, TANK},
        landing::{build_landing, LandingSpec, PAD},
        nuclear::{self, Nuclear},
        planetary::{self, Agriculture, Captive, ScrapSort},
        platform::{build_depot, prepare_ground_supply, prepare_starter_ground_supply, DepotSpec, PlatformSupply, ROBOT},
        production::{self, Chain, Labs, Smelting, Stage, Steam, Tiers},
        sa_machines::{
            build_chem_fluid_row, build_cryogenic_row, build_emp_row, foundries_for_output, machines_for_arms, SaSpec,
            ROW_MACHINES,
        },
        sa_power::SpacePower,
        solar::{solar_blocks, solar_spec_for_kw, Sun, SUBSTATION},
    },
    upgrade_math::{power_capacity_w, POWER_HEADROOM},
};
use crate::logistics::LogisticsContext;
use crate::rules::{GameData, TechState};
use crate::world::{ExecUnit, Plan, PlanStep, WorldTransaction};
use indexmap::IndexMap;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Step kinds placement puts on the bus as a module slot, east of the ones there.
fn takes_bus_slot(kind: &str) -> bool {
    matches!(
        kind,
        "module" | "smelting" | "chemical_cell" | "lab_chain" | "raw_lane" | "silo" | "depot" | "export_depot"
    ) || kind.starts_with("sa_")
}

fn step_takes_bus_slot(step: &PlanStep) -> bool {
    step.params.get("_field_outpost") != Some(&json!(true)) && takes_bus_slot(&step.kind)
}

pub(super) fn uses_factory_bus(plan: &Plan) -> bool {
    plan.steps.iter().any(step_takes_bus_slot)
}

fn bus_module_layouts<'a>(plan: &'a Plan, data: &'a GameData) -> impl Iterator<Item = Layout> + 'a {
    plan.steps.iter()
        .filter(|step| step_takes_bus_slot(step) && !matches!(step.status.as_str(), "done" | "skipped"))
        .filter_map(move |step| production::layout(&step.kind, &json!(step.params), data).ok())
        .map(|layout| crate::geometry::bus_layout::normalize(&layout))
}

fn bus_module_size(layout: &Layout) -> (i64, i64) {
    let port_edge = layout.ports.iter().map(|port| port.x + 1).max().unwrap_or(0);
    let (width, depth) = layout.size();
    (width.max(port_edge), depth)
}

/// Reserve the existing bay and the planned expansion before selecting a
/// generator site. Future bus tiles are still empty during its preflight.
pub(super) fn factory_power_reservation(
    ctx: &LogisticsContext, plan: &Plan, data: &GameData,
) -> Result<Option<crate::core::BoxI>> {
    if !uses_factory_bus(plan) { return Ok(None); }
    let bus = ctx.bus_state(None).ok_or_else(|| Error::Command("先确定生产总线位置，再选址电站".into()))?;
    let default = crate::core::BoxI::new(bus.x0 - 12, bus.b - 36, bus.x0 + 228, bus.b + 60);
    let current = district::store(ctx)?.with_snapshot(Some(&ctx.surface()), |snap| {
        snap.spatial.districts.get(&plan.district_id).map_or(default, |lease| lease.bounds)
    })?;
    let mut widths = Vec::new();
    let mut depth = 0;
    let mut items = HashSet::new();
    for layout in bus_module_layouts(plan, data) {
        let (width, module_depth) = bus_module_size(&layout);
        widths.push(width);
        depth = depth.max(module_depth);
        for item in layout.ports.iter().flat_map(|port| &port.items) {
            if !data.is_fluid(item) && bus.lane_of(item).is_none() {
                items.insert(item.clone());
            }
        }
    }
    Ok(Some(projected_factory_box(&bus, current, &widths, depth, items.len() as i64)))
}

fn projected_factory_box(bus: &BusState, current: crate::core::BoxI, widths: &[i64], depth: i64, new_lanes: i64) -> crate::core::BoxI {
    let geom = bus.geom();
    crate::core::BoxI::new(
        current.x0,
        current.y0.min(geom.north_edge((bus.rows() + new_lanes + 4).max(1))),
        current.x1.max(district::projected_end(bus, widths) + 4),
        current.y1.max(geom.slot_y() + depth + 2),
    )
}

#[cfg(test)]
mod power_reservation_tests {
    use super::*;
    use crate::core::{BoxI, Tile};

    #[test]
    fn s1_generator_cannot_take_the_bus_or_its_future_extension() {
        let fixture: Json = serde_json::from_str(include_str!("../../tests/fixtures/s1_power_reservation.json")).unwrap();
        let origin: Tile = serde_json::from_value(fixture["origin"].clone()).unwrap();
        let boxed = |key| {
            let [x0, y0, x1, y1]: [i64; 4] = serde_json::from_value(fixture[key].clone()).unwrap();
            BoxI::new(x0, y0, x1, y1)
        };
        let bus = BusState::new(origin.0, origin.1);
        let lease = boxed("lease");
        let reserve = projected_factory_box(&bus, lease, &[96, 84, 108, 124], 12, 30);
        assert!(reserve.overlaps(&boxed("generator")));
        assert!(reserve.x1 > lease.x1);
        assert!(reserve.y0 < lease.y0);
        assert!(!reserve.overlaps(&BoxI::new(49, lease.y1 + 4, 61, lease.y1 + 21)));
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PackBottleneckRow {
    pub pack: String,
    pub amount: f64,
    pub made_per_s: f64,
    pub used_per_s: f64,
    pub need_per_s: f64,
    pub deficit_per_s: f64,
    pub surplus_per_s: f64,
    pub missing_labs: u64,
    pub status: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResearchBottleneckReport {
    pub surface: String,
    pub status: &'static str,
    pub research: Option<String>,
    pub progress: Option<f64>,
    pub is_trigger_tech: bool,
    pub trigger: Option<String>,
    pub trigger_item: Option<String>,
    pub trigger_count: Option<i64>,
    pub required_packs: Vec<String>,
    pub packs: IndexMap<String, PackBottleneckRow>,
    pub labs: u64,
    pub compatible_labs: u64,
    pub unpowered_labs: u64,
    pub active_labs: u64,
    pub missing_pack_labs: u64,
    pub unfed_labs: u64,
    pub unfed_labs_by_missing_pack: IndexMap<String, u64>,
    pub idle_labs_by_missing_pack: IndexMap<String, u64>,
    pub bottleneck_pack: Option<String>,
    pub deficit_per_s: f64,
    pub summary: String,
}

impl ResearchBottleneckReport {
    pub(crate) fn to_json(&self) -> Json {
        let packs: IndexMap<String, Json> = self
            .packs
            .iter()
            .map(|(name, row)| {
                (
                    name.clone(),
                    json!({
                        "amount": row.amount,
                        "made_per_s": py_round(row.made_per_s, 3),
                        "made_per_min": py_round(row.made_per_s * 60.0, 1),
                        "used_per_s": py_round(row.used_per_s, 3),
                        "used_per_min": py_round(row.used_per_s * 60.0, 1),
                        "need_per_s": py_round(row.need_per_s, 3),
                        "need_per_min": py_round(row.need_per_s * 60.0, 1),
                        "shortfall_per_s": py_round(row.deficit_per_s, 3),
                        "deficit_per_s": py_round(row.deficit_per_s, 3),
                        "deficit_per_min": py_round(row.deficit_per_s * 60.0, 1),
                        "surplus_per_s": py_round(row.surplus_per_s, 3),
                        "missing_labs": row.missing_labs,
                        "status": row.status,
                    }),
                )
            })
            .collect();
        let mut out = json!({
            "surface": self.surface,
            "status": self.status,
            "research": self.research,
            "progress": self.progress.map(|p| py_round(p, 3)),
            "progress_pct": self.progress.map(|p| py_round(p * 100.0, 1)),
            "is_trigger_tech": self.is_trigger_tech,
            "required_packs": self.required_packs,
            "packs": packs,
            "labs": self.labs,
            "compatible_labs": self.compatible_labs,
            "unpowered_labs": self.unpowered_labs,
            "active_labs": self.active_labs,
            "missing_pack_labs": self.missing_pack_labs,
            "unfed_labs": self.unfed_labs,
            "unfed_labs_by_missing_pack": self.unfed_labs_by_missing_pack,
            "idle_labs_by_missing_pack": self.idle_labs_by_missing_pack,
            "bottleneck": self.bottleneck_pack,
            "bottleneck_pack": self.bottleneck_pack,
            "deficit_per_s": py_round(self.deficit_per_s, 3),
            "deficit_per_min": py_round(self.deficit_per_s * 60.0, 1),
            "summary": self.summary,
        });
        if self.is_trigger_tech {
            out["trigger"] = json!(self.trigger);
            if self.trigger_item.is_some() {
                out["trigger_item"] = json!(self.trigger_item);
            }
            if self.trigger_count.is_some() {
                out["trigger_count"] = json!(self.trigger_count);
            }
        }
        out
    }

    pub(crate) fn to_compact_json(&self) -> Json {
        json!({
            "status": self.status,
            "research": self.research,
            "bottleneck_pack": self.bottleneck_pack,
            "deficit_per_s": py_round(self.deficit_per_s, 3),
            "missing_pack_labs": self.missing_pack_labs,
            "unfed_labs": self.unfed_labs,
            "idle_labs_by_missing_pack": self.idle_labs_by_missing_pack,
            "summary": self.summary,
        })
    }
}

/// Attach the world store's lab-block feed routes to a `research_supply` reply.
pub(crate) fn attach_lab_blocks(raw: &mut Json, ctx: &LogisticsContext, surface: &str) {
    let blocks = lab_block_feeds(ctx, surface);
    if blocks.is_empty() {
        return;
    }
    let rows: Vec<Json> = blocks
        .into_iter()
        .map(|(x, y, packs)| json!({"x": x, "y": y, "packs": packs}))
        .collect();
    raw["lab_blocks"] = json!(rows);
}

/// Lab world center tile -> packs routed to that lab's `lab_chain`/`sa_biolab` block.
pub(crate) fn lab_block_feeds(ctx: &LogisticsContext, surface: &str) -> Vec<(i64, i64, Vec<String>)> {
    let Some(store) = ctx.store.as_ref() else {
        return Vec::new();
    };
    store
        .with_snapshot(Some(surface), |snapshot| {
            let mut out = Vec::new();
            for blob in snapshot.district_data.values() {
                let Some(state) = blob.get("bus_state") else {
                    continue;
                };
                let Ok(bus) = serde_json::from_value::<BusState>(state.clone()) else {
                    continue;
                };
                for module in bus.modules.iter().chain(bus.detached.iter()) {
                    if !matches!(module.kind.as_str(), "lab_chain" | "sa_biolab") {
                        continue;
                    }
                    let mut packs: Vec<String> = module
                        .info
                        .get("packs")
                        .and_then(Json::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Json::as_str)
                        .map(str::to_owned)
                        .collect();
                    if packs.is_empty() {
                        for port in &module.ports {
                            if port.kind == "in" {
                                for item in &port.items {
                                    if !packs.contains(item) {
                                        packs.push(item.clone());
                                    }
                                }
                            }
                        }
                    }
                    if packs.is_empty() {
                        continue;
                    }
                    for entity in &module.entities {
                        if !matches!(entity.name.as_str(), "lab" | "biolab") {
                            continue;
                        }
                        let center = entity.center();
                        out.push((
                            center.0.floor() as i64,
                            center.1.floor() as i64,
                            packs.clone(),
                        ));
                    }
                }
            }
            out
        })
        .unwrap_or_default()
}

pub(crate) fn analyze_research_bottleneck(
    raw: &Json,
    tech_state: &TechState,
    default_surface: &str,
) -> ResearchBottleneckReport {
    let surface = raw["surface"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(default_surface)
        .to_string();
    let research = raw["research"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let progress = raw["progress"].as_f64().map(|p| p.clamp(0.0, 1.0));
    let raw_labs = raw["labs"].as_u64().unwrap_or(0);
    let raw_compatible = raw["compatible_labs"].as_u64().unwrap_or(0);
    let unpowered_labs = raw["unpowered_labs"].as_u64().unwrap_or(0);

    let Some(name) = research else {
        return ResearchBottleneckReport {
            surface,
            status: "no_research",
            research: None,
            progress: None,
            is_trigger_tech: false,
            trigger: None,
            trigger_item: None,
            trigger_count: None,
            required_packs: Vec::new(),
            packs: IndexMap::new(),
            labs: raw_labs,
            compatible_labs: 0,
            unpowered_labs: 0,
            active_labs: 0,
            missing_pack_labs: 0,
            unfed_labs: 0,
            unfed_labs_by_missing_pack: IndexMap::new(),
            idle_labs_by_missing_pack: IndexMap::new(),
            bottleneck_pack: None,
            deficit_per_s: 0.0,
            summary: "当前没有正在进行的研究".into(),
        };
    };

    let tech_meta = tech_state.techs.get(&name);
    let raw_packs = raw["packs"].as_object();
    let has_raw_packs = raw_packs.is_some_and(|m| !m.is_empty());
    let trigger_tech = raw["is_trigger_tech"] == true
        || (!has_raw_packs
            && tech_meta.is_none_or(|t| t.trigger.is_some() || t.ingredients.is_empty()));

    if trigger_tech {
        let trigger = raw["trigger"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| tech_meta.and_then(|t| t.trigger.clone()));
        let trigger_item = tech_meta.and_then(|t| t.trigger_item.clone());
        let trigger_count = tech_meta.and_then(|t| (t.trigger_count > 0).then_some(t.trigger_count));
        let summary = match &trigger {
            Some(tr) => format!(
                "当前科技 {name} 为触发式科技（trigger={tr}），无需科技包，请通过游戏动作或 satisfy_research_trigger 解锁"
            ),
            None => format!(
                "当前科技 {name} 为触发式科技（无需科技包），请通过游戏动作或 satisfy_research_trigger 解锁"
            ),
        };
        return ResearchBottleneckReport {
            surface,
            status: "trigger_tech",
            research: Some(name),
            progress,
            is_trigger_tech: true,
            trigger,
            trigger_item,
            trigger_count,
            required_packs: Vec::new(),
            packs: IndexMap::new(),
            labs: raw_labs,
            compatible_labs: raw_compatible,
            unpowered_labs,
            active_labs: raw_compatible.saturating_sub(unpowered_labs),
            missing_pack_labs: 0,
            unfed_labs: 0,
            unfed_labs_by_missing_pack: IndexMap::new(),
            idle_labs_by_missing_pack: IndexMap::new(),
            bottleneck_pack: None,
            deficit_per_s: 0.0,
            summary,
        };
    }

    let mut required_packs: Vec<String> = if let Some(map) = raw_packs.filter(|m| !m.is_empty()) {
        map.keys().cloned().collect()
    } else if let Some(meta) = tech_meta {
        meta.ingredients.keys().cloned().collect()
    } else {
        Vec::new()
    };
    required_packs.sort();

    let mut packs = IndexMap::new();
    let mut idle_labs_by_missing_pack = IndexMap::new();
    for pack in &required_packs {
        let row = raw_packs.and_then(|m| m.get(pack));
        let amount = row
            .and_then(|r| r["amount"].as_f64())
            .or_else(|| tech_meta.and_then(|m| m.ingredients.get(pack).copied()))
            .unwrap_or(1.0);
        let made_per_s = row.and_then(|r| r["made_per_s"].as_f64()).unwrap_or(0.0).max(0.0);
        let used_per_s = row.and_then(|r| r["used_per_s"].as_f64()).unwrap_or(0.0).max(0.0);
        let need_per_s = row.and_then(|r| r["need_per_s"].as_f64()).unwrap_or(0.0).max(0.0);
        let deficit_per_s = row
            .and_then(|r| r["shortfall_per_s"].as_f64().or_else(|| r["deficit_per_s"].as_f64()))
            .unwrap_or_else(|| (need_per_s - made_per_s).max(0.0))
            .max(0.0);
        let surplus_per_s = (made_per_s - need_per_s).max(0.0);
        let missing_labs = row.and_then(|r| r["missing_labs"].as_u64()).unwrap_or(0);
        if missing_labs > 0 {
            idle_labs_by_missing_pack.insert(pack.clone(), missing_labs);
        }
        packs.insert(
            pack.clone(),
            PackBottleneckRow {
                pack: pack.clone(),
                amount,
                made_per_s,
                used_per_s,
                need_per_s,
                deficit_per_s,
                surplus_per_s,
                missing_labs,
                status: "ok",
            },
        );
    }

    let mut unfed_labs: u64 = 0;
    let mut powered_unfed_any: u64 = 0;
    let mut powered_unfed_by_pack: IndexMap<String, u64> = IndexMap::new();
    let mut removed_missing_pack_labs: u64 = 0;
    let mut lab_blocks: HashMap<(i64, i64), HashSet<&str>> = HashMap::new();
    for block in raw["lab_blocks"].as_array().into_iter().flatten() {
        let Some((x, y)) = block["x"].as_i64().zip(block["y"].as_i64()) else {
            continue;
        };
        let packs: HashSet<&str> = block["packs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Json::as_str)
            .collect();
        lab_blocks.insert((x, y), packs);
    }
    let mut adjusted_packs: HashSet<String> = HashSet::new();
    if !lab_blocks.is_empty() {
        if let Some(details) = raw["lab_positions"].as_array() {
            for detail in details {
                let Some((x, y)) = detail["x"].as_i64().zip(detail["y"].as_i64()) else {
                    continue;
                };
                let Some(fed) = lab_blocks.get(&(x, y)) else {
                    continue;
                };
                if detail["compatible"].as_bool() == Some(false) {
                    continue;
                }
                let powered = detail["powered"].as_bool().unwrap_or(false);
                let active = detail["active"].as_bool().unwrap_or(false);
                let units = detail["units"].as_f64().unwrap_or(0.0).max(0.0);
                let missing: HashSet<&str> = detail["missing"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Json::as_str)
                    .collect();
                let mut lab_unfed = false;
                let mut has_routed_missing = false;
                for pack in &required_packs {
                    let Some(row) = packs.get_mut(pack) else {
                        continue;
                    };
                    if fed.contains(pack.as_str()) {
                        if powered && active && missing.contains(pack.as_str()) {
                            has_routed_missing = true;
                        }
                    } else {
                        lab_unfed = true;
                        if powered {
                            *powered_unfed_by_pack.entry(pack.clone()).or_insert(0) += 1;
                        }
                        if powered && active {
                            row.need_per_s = (row.need_per_s - units * row.amount).max(0.0);
                            if missing.contains(pack.as_str()) {
                                row.missing_labs = row.missing_labs.saturating_sub(1);
                            }
                            adjusted_packs.insert(pack.clone());
                        }
                    }
                }
                if lab_unfed {
                    unfed_labs += 1;
                    if powered {
                        powered_unfed_any += 1;
                    }
                }
                if powered && active && !missing.is_empty() && !has_routed_missing {
                    removed_missing_pack_labs += 1;
                }
            }
        }
    }
    for pack in &adjusted_packs {
        if let Some(row) = packs.get_mut(pack) {
            row.need_per_s = py_round(row.need_per_s, 3);
            row.deficit_per_s = (row.need_per_s - row.made_per_s).max(0.0);
            row.surplus_per_s = (row.made_per_s - row.need_per_s).max(0.0);
        }
    }
    let mut unfed_labs_by_missing_pack = IndexMap::new();
    if unfed_labs > 0 {
        for pack in &required_packs {
            let count = raw["lab_positions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|detail| {
                    let (x, y) = detail["x"].as_i64().zip(detail["y"].as_i64())?;
                    let fed = lab_blocks.get(&(x, y))?;
                    (detail["compatible"].as_bool() != Some(false) && !fed.contains(pack.as_str()))
                        .then_some(())
                })
                .count() as u64;
            if count > 0 {
                unfed_labs_by_missing_pack.insert(pack.clone(), count);
            }
        }
    }
    idle_labs_by_missing_pack.clear();
    for (pack, row) in &packs {
        if row.missing_labs > 0 {
            idle_labs_by_missing_pack.insert(pack.clone(), row.missing_labs);
        }
    }

    let max_missing = packs.values().map(|p| p.missing_labs).max().unwrap_or(0);
    let raw_missing_pack_labs = raw["missing_pack_labs"].as_u64();
    let missing_pack_labs = match raw_missing_pack_labs {
        Some(v) => v.saturating_sub(removed_missing_pack_labs).max(max_missing),
        None => max_missing,
    };
    let mut compatible_labs = raw_compatible;
    if compatible_labs == 0 && missing_pack_labs > 0 {
        compatible_labs = missing_pack_labs + unpowered_labs;
    }
    let labs = raw_labs.max(compatible_labs);
    let active_labs = compatible_labs.saturating_sub(unpowered_labs);
    let no_fed_pack = if active_labs > 0 {
        required_packs.iter().find_map(|pack| {
            let n = powered_unfed_by_pack.get(pack).copied().unwrap_or(0);
            (n > 0 && n >= active_labs).then(|| pack.clone())
        })
    } else {
        None
    };
    let running_labs = active_labs.saturating_sub(powered_unfed_any);

    let mut bottleneck_pack: Option<String> = None;
    if active_labs > 0 {
        let starving = packs
            .values()
            .filter(|r| r.missing_labs > 0)
            .max_by(|a, b| {
                a.missing_labs
                    .cmp(&b.missing_labs)
                    .then_with(|| a.deficit_per_s.total_cmp(&b.deficit_per_s))
                    .then_with(|| b.made_per_s.total_cmp(&a.made_per_s))
                    .then_with(|| b.pack.cmp(&a.pack))
            });
        if let Some(best) = starving {
            bottleneck_pack = Some(best.pack.clone());
        } else if let Some(short) = packs
            .values()
            .filter(|r| r.deficit_per_s > 1e-4)
            .max_by(|a, b| {
                a.deficit_per_s
                    .total_cmp(&b.deficit_per_s)
                    .then_with(|| b.made_per_s.total_cmp(&a.made_per_s))
                    .then_with(|| b.pack.cmp(&a.pack))
            })
        {
            bottleneck_pack = Some(short.pack.clone());
        }
    }

    if let Some(pack) = &no_fed_pack {
        bottleneck_pack = Some(pack.clone());
    }
    let deficit_per_s = bottleneck_pack
        .as_deref()
        .and_then(|bp| packs.get(bp))
        .map_or(0.0, |row| row.deficit_per_s);

    for (pack, row) in &mut packs {
        row.status = if bottleneck_pack.as_deref() == Some(pack.as_str()) {
            if row.deficit_per_s > 1e-4 {
                "bottleneck"
            } else {
                "delivery_blocked"
            }
        } else if row.missing_labs > 0 {
            if row.deficit_per_s > 1e-4 {
                "shortage"
            } else {
                "delivery_blocked"
            }
        } else if row.deficit_per_s > 1e-4 {
            "shortage"
        } else if row.need_per_s > 1e-4 && row.made_per_s >= row.need_per_s * 1.25 {
            "surplus"
        } else {
            "ok"
        };
    }

    let pct_str = progress
        .map(|p| format!("（{:.1}%）", p * 100.0))
        .unwrap_or_default();
    let (status, summary) = if labs == 0 {
        (
            "no_labs",
            format!(
                "当前研究 {name}{pct_str} 需要 {}，但 {surface} 上没有实验室",
                required_packs.join("、")
            ),
        )
    } else if compatible_labs == 0 {
        (
            "no_compatible_labs",
            format!(
                "当前研究 {name}{pct_str} 需要 {}，但 {labs} 台实验室均不兼容所需科技包",
                required_packs.join("、")
            ),
        )
    } else if active_labs == 0 {
        (
            "unpowered_labs",
            format!(
                "当前研究 {name}{pct_str} 有 {compatible_labs} 台兼容实验室但全部断电，请先恢复供电"
            ),
        )
    } else if let Some(pack) = no_fed_pack.as_deref() {
        let n = unfed_labs_by_missing_pack
            .get(pack)
            .copied()
            .unwrap_or(unfed_labs);
        (
            "no_fed_labs",
            format!(
                "当前研究 {name}{pct_str} 所需 {pack} 没有任何已供电实验室接入供料路线（{n} 台实验室没有 {pack} 供料路线），研究已停止；请先给实验室接入 {pack}"
            ),
        )
    } else if let Some(bp) = bottleneck_pack.as_deref() {
        let row = &packs[bp];
        if row.deficit_per_s > 1e-4 {
            let lab_note = if row.missing_labs > 0 {
                format!("{}/{} 台实验室缺料", row.missing_labs, active_labs)
            } else {
                "实验室暂有库存余料".into()
            };
            (
                "shortage",
                format!(
                    "当前研究 {name}{pct_str} 卡在 {bp}，差 {:.2}/s（产能 {:.2}/s，需求 {:.2}/s，{lab_note}）",
                    row.deficit_per_s, row.made_per_s, row.need_per_s
                ),
            )
        } else {
            (
                "delivery_blocked",
                format!(
                    "当前研究 {name}{pct_str} 卡在 {bp} 配送（{}/{} 台实验室缺料；产能 {:.2}/s >= 需求 {:.2}/s，请检查传送带/跨区接带或 supply_ports）",
                    row.missing_labs, active_labs, row.made_per_s, row.need_per_s
                ),
            )
        }
    } else {
        let unfed_note = if unfed_labs > 0 {
            format!("，另有 {unfed_labs} 台实验室缺少供料路线")
        } else {
            String::new()
        };
        (
            "healthy",
            format!(
                "当前研究 {name}{pct_str} 科技包供给正常，{running_labs} 台实验室运行中{unfed_note}（所需：{}）",
                required_packs.join("、")
            ),
        )
    };

    ResearchBottleneckReport {
        surface,
        status,
        research: Some(name),
        progress,
        is_trigger_tech: false,
        trigger: None,
        trigger_item: None,
        trigger_count: None,
        required_packs,
        packs,
        labs,
        compatible_labs,
        unpowered_labs,
        active_labs,
        missing_pack_labs,
        unfed_labs,
        unfed_labs_by_missing_pack,
        idle_labs_by_missing_pack,
        bottleneck_pack,
        deficit_per_s,
        summary,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScienceGuardDecision {
    Allow,
    Warn(String),
    Reject(String),
}

fn is_off_planet_science_pack(pack: &str) -> bool {
    matches!(
        pack,
        "space-science-pack"
            | "metallurgic-science-pack"
            | "electromagnetic-science-pack"
            | "agricultural-science-pack"
            | "cryogenic-science-pack"
            | "promethium-science-pack"
    )
}

fn evaluate_science_production_guard(
    report: &ResearchBottleneckReport,
    product: &str,
    added_labs: i64,
    force: bool,
) -> ScienceGuardDecision {
    let Some(bp) = report.bottleneck_pack.as_deref() else {
        return ScienceGuardDecision::Allow;
    };
    if bp == product {
        return ScienceGuardDecision::Allow;
    }
    let Some(bp_row) = report.packs.get(bp) else {
        return ScienceGuardDecision::Allow;
    };
    let research = report.research.as_deref().unwrap_or("当前研究");
    let sel = report.packs.get(product);
    let product_saturated = sel.is_some_and(|row| {
        row.missing_labs == 0 && row.need_per_s > 1e-4 && row.made_per_s >= row.need_per_s
    });
    let product_clearly_overproduced = sel.is_some_and(|row| {
        row.missing_labs == 0
            && row.need_per_s > 1e-4
            && (row.made_per_s >= row.need_per_s * 1.25
                || (row.made_per_s >= row.need_per_s && bp_row.made_per_s <= row.made_per_s * 0.5))
    });
    let severe_starvation = bp_row.missing_labs >= 2
        || (bp_row.missing_labs > 0
            && report.active_labs > 0
            && bp_row.missing_labs * 2 >= report.active_labs);
    let gap = if bp_row.deficit_per_s > 1e-4 {
        format!(
            "差 {:.2}/s（产能 {:.2}/s，需求 {:.2}/s）",
            bp_row.deficit_per_s, bp_row.made_per_s, bp_row.need_per_s
        )
    } else {
        format!(
            "产能 {:.2}/s 已达需求 {:.2}/s 但未送入实验室（请检查传送带/跨区接带或 supply_ports）",
            bp_row.made_per_s, bp_row.need_per_s
        )
    };

    if product_saturated && bp_row.missing_labs > 0 && (severe_starvation || product_clearly_overproduced) {
        let sel_row = sel.unwrap();
        let msg = format!(
            "研究瓶颈护栏拦截：当前研究 {research} 卡在 {bp}（{}/{} 台实验室缺料，{gap}）；\
             {product} 已富余/满足需求（产能 {:.2}/s，需求 {:.2}/s，缺料实验室 0 台），请先补齐 {bp}；\
             确需继续扩建 {product} 请传 spec.force=true",
            bp_row.missing_labs, report.active_labs, sel_row.made_per_s, sel_row.need_per_s
        );
        return if force {
            ScienceGuardDecision::Warn(format!("已通过 force=true 跳过{msg}"))
        } else {
            ScienceGuardDecision::Reject(msg)
        };
    }

    if added_labs > 0 && bp_row.missing_labs > 0 {
        let msg = format!(
            "研究瓶颈护栏拦截：当前研究 {research} 卡在 {bp}（{}/{} 台实验室缺料，{gap}），\
             此时继续随 {product} 附加新建 {added_labs} 台实验室只会增加空转实验室；\
             请先解决 {bp}，确需继续请传 spec.force=true",
            bp_row.missing_labs, report.active_labs
        );
        if severe_starvation && bp_row.deficit_per_s > 1e-4 && report.active_labs >= 2 {
            return if force {
                ScienceGuardDecision::Warn(format!("已通过 force=true 跳过{msg}"))
            } else {
                ScienceGuardDecision::Reject(msg)
            };
        }
        return ScienceGuardDecision::Warn(format!(
            "当前研究 {research} 缺 {bp}（{}/{} 台实验室缺料，{gap}），附加新建 {added_labs} 台实验室可能空转",
            bp_row.missing_labs, report.active_labs
        ));
    }

    if product_saturated && (bp_row.missing_labs > 0 || bp_row.deficit_per_s > 1e-4) {
        return ScienceGuardDecision::Warn(format!(
            "当前研究 {research} 缺 {bp}（{}/{} 台实验室缺料，{gap}），{product} 产能已满足当前需求",
            bp_row.missing_labs, report.active_labs
        ));
    }

    ScienceGuardDecision::Allow
}

fn evaluate_research_lab_guard(
    report: &ResearchBottleneckReport,
    tech_name: &str,
    tech_uses_bottleneck: bool,
    planned_labs: i64,
    plan_produces_bottleneck: bool,
    local_bus_has_bottleneck: bool,
    local_bus_spare: f64,
    force: bool,
) -> ScienceGuardDecision {
    if planned_labs <= 0 {
        return ScienceGuardDecision::Allow;
    }
    let Some(bp) = report.bottleneck_pack.as_deref() else {
        return ScienceGuardDecision::Allow;
    };
    if plan_produces_bottleneck {
        return ScienceGuardDecision::Allow;
    }
    if is_off_planet_science_pack(bp) && local_bus_has_bottleneck && tech_uses_bottleneck {
        return ScienceGuardDecision::Allow;
    }
    let Some(bp_row) = report.packs.get(bp) else {
        return ScienceGuardDecision::Allow;
    };
    if !tech_uses_bottleneck {
        return ScienceGuardDecision::Allow;
    }
    if report.status == "no_fed_labs" && bp_row.made_per_s <= 1e-4 {
        let research = report.research.as_deref().unwrap_or("当前研究");
        let unfed = report
            .unfed_labs_by_missing_pack
            .get(bp)
            .copied()
            .unwrap_or(report.unfed_labs);
        let severe = report.active_labs >= 4
            && (unfed >= 2 || (unfed > 0 && unfed * 2 >= report.active_labs));
        let msg = format!(
            "研究瓶颈护栏拦截：当前研究 {research} 所需 {bp} 没有任何实验室接入供料路线（{unfed} 台实验室没有 {bp} 路线），且 {bp} 没有产出；请先规划 {bp} 产线，确需继续请传 spec.force=true"
        );
        return if severe {
            if force {
                ScienceGuardDecision::Warn(format!("已通过 force=true 跳过{msg}"))
            } else {
                ScienceGuardDecision::Reject(msg)
            }
        } else {
            ScienceGuardDecision::Warn(format!(
                "当前研究 {research} 所需 {bp} 没有产出且没有实验室接入供料路线（{unfed} 台缺路线），新增实验室可能空转；请先补齐 {bp} 产线"
            ))
        };
    }
    if bp_row.missing_labs == 0 && bp_row.deficit_per_s <= 1e-4 {
        return ScienceGuardDecision::Allow;
    }
    // If this research plan reuses an unconsumed local/imported lane of the bottleneck pack
    // whose spare ledger capacity already covers the apparent deficit (e.g. a freshly built
    // science-pack lane backed up with 0 consumers before labs tap it), allow connecting labs.
    let effective_deficit = (bp_row.deficit_per_s - local_bus_spare.max(0.0)).max(0.0);
    if tech_uses_bottleneck && local_bus_spare > 1e-4 && effective_deficit <= 1e-4 {
        return ScienceGuardDecision::Allow;
    }
    let research = report.research.as_deref().unwrap_or("当前研究");
    // The spare lane may not cover the old labs' gap and still feed every new lab in full:
    // those labs will not stand idle, so only say what is still missing.
    let per_lab = bp_row.need_per_s / report.active_labs.max(1) as f64;
    let new_need = per_lab * planned_labs as f64;
    if tech_uses_bottleneck && local_bus_spare > 1e-4 && new_need > 1e-6 && local_bus_spare + 1e-9 >= new_need {
        return ScienceGuardDecision::Warn(format!(
            "{research} 的旧实验室仍缺 {bp}（{}/{} 台缺料，差 {:.2}/s）；新增 {planned_labs} 台实验室约用 {new_need:.2}/s，\
             由总线上没人取料的 {bp} 余量 {local_bus_spare:.2}/s 供应，不会空转；旧实验室要另接 {bp}",
            bp_row.missing_labs, report.active_labs, bp_row.deficit_per_s
        ));
    }
    let gap = if bp_row.deficit_per_s > 1e-4 {
        format!(
            "差 {:.2}/s（产能 {:.2}/s，需求 {:.2}/s）",
            bp_row.deficit_per_s, bp_row.made_per_s, bp_row.need_per_s
        )
    } else {
        format!(
            "产能 {:.2}/s 已达需求 {:.2}/s 但未送入实验室（请检查传送带/跨区接带或 supply_ports）",
            bp_row.made_per_s, bp_row.need_per_s
        )
    };
    let severe = report.active_labs >= 4
        && (bp_row.missing_labs >= 2
            || (bp_row.missing_labs > 0 && bp_row.missing_labs * 2 >= report.active_labs));
    let worsens_bottleneck = effective_deficit > 1e-4 || !local_bus_has_bottleneck;

    if severe && worsens_bottleneck {
        let msg = format!(
            "研究瓶颈护栏拦截：当前研究 {research} 卡在 {bp}（{}/{} 台实验室缺料，{gap}），\
             本次为 {tech_name} 新增 {planned_labs} 台实验室且未补充 {bp} 产线，只会增加空转实验室；\
             请先扩建或接通 {bp}，确需继续请传 spec.force=true",
            bp_row.missing_labs, report.active_labs
        );
        return if force {
            ScienceGuardDecision::Warn(format!("已通过 force=true 跳过{msg}"))
        } else {
            ScienceGuardDecision::Reject(msg)
        };
    }

    ScienceGuardDecision::Warn(format!(
        "当前研究 {research} 缺 {bp}（{}/{} 台实验室缺料，{gap}），新增 {planned_labs} 台实验室前建议先补齐 {bp}",
        bp_row.missing_labs, report.active_labs
    ))
}

fn apply_science_guard(
    ctx: &LogisticsContext,
    goal: &str,
    product: &str,
    spec: &Json,
    compiler: &mut Compiler,
    local_available: &IndexMap<String, f64>,
    planned_labs: i64,
    research_packs: Option<&HashSet<String>>,
) -> Result<()> {
    let checks_pack = matches!(goal, "production" | "module")
        && compiler.data.lab_inputs.contains(&product.to_string());
    let checks_research = goal == "research" && planned_labs > 0;
    if !checks_pack && !checks_research {
        return Ok(());
    }
    let surface = ctx.surface();
    let Ok(mut raw) = ctx.bridge().call("research_supply", json!({"surface": surface})) else {
        return Ok(());
    };
    attach_lab_blocks(&mut raw, ctx, &surface);
    let report = analyze_research_bottleneck(&raw, &compiler.tech, &surface);
    let force = spec["force"] == true;
    let decision = if checks_pack {
        evaluate_science_production_guard(&report, product, planned_labs, force)
    } else {
        let bp = report.bottleneck_pack.as_deref();
        let tech_uses_bottleneck = bp.is_some_and(|pack| {
            research_packs.is_some_and(|set| set.contains(pack))
        });
        let plan_produces_bottleneck = bp.is_some_and(|pack| {
            compiler.plan.steps.iter().any(|step| {
                step.kind != "external_lane"
                    && step.outputs.get(pack).copied().unwrap_or(0.0) > 1e-6
            })
        });
        let local_bus_spare = bp.map_or(0.0, |pack| {
            let local = local_available.get(pack).copied().unwrap_or(0.0).max(0.0);
            let imported = compiler
                .plan
                .steps
                .iter()
                .filter(|step| step.kind == "external_lane")
                .map(|step| step.outputs.get(pack).copied().unwrap_or(0.0).max(0.0))
                .sum::<f64>();
            local + imported
        });
        let local_bus_has_bottleneck = local_bus_spare > 1e-6
            || bp.is_some_and(|pack| {
                compiler
                    .bus
                    .as_ref()
                    .is_some_and(|b| b.lanes.iter().any(|l| l.item == pack && l.supply > 1e-6))
            });
        evaluate_research_lab_guard(
            &report,
            product,
            tech_uses_bottleneck,
            planned_labs,
            plan_produces_bottleneck,
            local_bus_has_bottleneck,
            local_bus_spare,
            force,
        )
    };
    match decision {
        ScienceGuardDecision::Allow => Ok(()),
        ScienceGuardDecision::Warn(msg) => {
            compiler.plan.warnings.push(msg);
            Ok(())
        }
        ScienceGuardDecision::Reject(msg) => Err(Error::Command(msg)),
    }
}

const ROOM_ADVICE: &str = "请先用 world_context 新建一个工业区（不指定原点会自动找一块空地）再规划，或把计划拆小；\
    确认只建得下的前半段可加 allow_partial=true";
/// A ground supply station loads the silo in its own district, so it cannot overflow
/// into an empty one. It is refused only when the lease itself cannot reach far enough.
const PLATFORM_ROOM_ADVICE: &str = "补给站要和发射井在同一个工业区：请先清掉挡路的建筑，\
    或用 world_context 新建一个工业区、在那里建好发射井，再规划平台";

/// Refuse a plan whose bus modules cannot all fit before the district runs into a
/// neighbour. Placement used to find out only at the module that no longer fit,
/// after the ones before it were built, and that half chain was then abandoned.
fn check_room(
    owner: &LogisticsContext, did: &str, bus: &BusState, plan: &Plan, data: &GameData, platform: bool,
) -> Result<()> {
    let sizes: Vec<_> = bus_module_layouts(plan, data).map(|layout| bus_module_size(&layout)).collect();
    if sizes.is_empty() {
        return Ok(());
    }
    let widths: Vec<i64> = sizes.iter().map(|s| s.0).collect();
    let depth = sizes.iter().map(|s| s.1).max().unwrap_or(0);
    let (room, advice) = if platform {
        (district::lease_east(owner, did, bus, &widths)?, PLATFORM_ROOM_ADVICE.to_string())
    } else {
        let needed = 4 + widths.iter().map(|width| width + bus.slot_gap).sum::<i64>();
        // Modules start below the bus, while a district's depth counts from its origin.
        let south = depth + bus.geom().slot_y() - bus.b;
        (district::room_east(owner, did, bus, &widths, depth)?, format!("{ROOM_ADVICE}。新工业区可填 width={needed}、depth={south}，自动选址会找够大的空地"))
    };
    match room {
        Ok(()) => Ok(()),
        Err(why) => Err(Error::Command(format!(
            "工业区 {did} 放不下这个计划的 {} 个总线模块：{why}。{advice}",
            widths.len()
        ))),
    }
}

/// Imports for the packs in `packs` this bus has none of, from another district's
/// spare lane; each import's rate is added to what the compiler counts as available.
fn lab_pack_imports<'a>(
    compiler: &mut Compiler,
    ctx: &LogisticsContext,
    surf: &str,
    did: &str,
    packs: impl Iterator<Item = &'a String>,
) -> Result<IndexMap<String, (f64, String)>> {
    if compiler.bus.is_none() {
        return Ok(IndexMap::new());
    }
    let data = compiler.data.clone();
    let available = &compiler.available;
    let imports = district::store(ctx)?.with_snapshot(Some(surf), |snap| {
        pack_imports(packs, available, |pack| {
            super::lane_selection::lane_sources(snap, data.clone(), pack, did)
                .into_iter()
                .next()
                .map(|source| (source.spare, source.district_id))
        })
    })?;
    for (pack, (rate, _)) in &imports {
        *compiler.available.entry(pack.clone()).or_default() += rate;
    }
    Ok(imports)
}

/// One `external_lane` step per import; the link to the source lane is made after the run.
fn push_imports(compiler: &mut Compiler, imports: &IndexMap<String, (f64, String)>) {
    for (pack, (rate, from)) in imports {
        let mut step = PlanStep::new(
            &format!("s{}-import", compiler.plan.steps.len() + 1),
            "external_lane",
            &format!("从 {from} 引入 {pack}"),
        );
        step.item = Some(pack.clone());
        step.params = district::map(json!({"item": pack, "rate": rate, "from": from}));
        step.outputs.insert(pack.clone(), *rate);
        compiler.plan.steps.push(step);
        compiler.plan.warnings.push(format!(
            "本区没有 {pack}，从 {from} 的余量车道引入 {}/s：建完后自动跨区接带，不再另建 {pack} 产线",
            fmt_g(*rate, 3)
        ));
    }
}

/// Labs a production plan adds beside its science pack. They are fed every pack the
/// research in progress needs when it uses this one, other packs coming from the bus
/// or another district; a lab short of one pack never runs.
fn production_labs(
    compiler: &mut Compiler,
    ctx: &LogisticsContext,
    surf: &str,
    did: &str,
    product: &str,
    rate: f64,
    labs: i64,
) -> Result<()> {
    let current = ctx.bridge().call("research_status", json!({})).ok()
        .and_then(|state| state["current"].as_str().map(str::to_owned))
        .and_then(|name| compiler.tech.techs.get(&name).cloned().map(|tech| (name, tech)))
        .filter(|(_, tech)| tech.seconds > 0.0 && tech.ingredients.contains_key(product));
    let Some((name, tech)) = current else {
        compiler.labs(labs, vec![product.into()], IndexMap::from([(product.into(), rate)]))?;
        return Ok(());
    };
    let packs: Vec<String> = tech.ingredients.keys().cloned().collect();
    let consumption = compiler.data.machine_of(compiler.research_lab(packs.len()))
        .map_or(1.0, |lab| lab.speed * lab.science_drain);
    let rates: IndexMap<String, f64> = tech.ingredients.iter()
        .map(|(pack, n)| (pack.clone(), if pack == product { rate } else { consumption * n * labs as f64 / tech.seconds }))
        .collect();
    let others: Vec<String> = packs.iter().filter(|pack| *pack != product).cloned().collect();
    let imports = lab_pack_imports(compiler, ctx, surf, did, others.iter())?;
    push_imports(compiler, &imports);
    let missing: Vec<&str> = others.iter()
        .filter(|pack| compiler.available.get(*pack).copied().unwrap_or(0.0) <= 1e-6)
        .map(String::as_str).collect();
    if !missing.is_empty() {
        compiler.plan.warnings.push(format!(
            "当前研究 {name} 还要 {}，本区和其他工业区都没有余量：这些研究中心要等它们到了才会动",
            missing.join("、")
        ));
    }
    compiler.labs(labs, packs, rates)
}

/// Least spare a lane elsewhere must have before a research plan imports a pack from it.
const MIN_PACK_IMPORT: f64 = 0.05;

/// 目标科技及其尚未研究的常规前置科技列表（跳过已研究、触发式与无科技包前置）。
fn research_closure_techs<'a>(
    tech: &'a TechState,
    target: &'a crate::rules::tech::Tech,
) -> Vec<&'a crate::rules::tech::Tech> {
    let mut out = vec![target];
    for prereq_name in tech.closure(std::slice::from_ref(&target.name)) {
        if prereq_name == target.name {
            continue;
        }
        let Some(prereq) = tech.techs.get(&prereq_name) else {
            continue;
        };
        if prereq.researched || prereq.trigger.is_some() || prereq.ingredients.is_empty() {
            continue;
        }
        out.push(prereq);
    }
    out
}

/// 目标科技及其尚未研究的前置闭包的全部所需科技包并集：
/// 例如规划 `planet-discovery-aquilo` 时自动纳入未研究前置 `rocket-turret` 的 `military-science-pack`，
/// 规划 `stellar-discovery-solar-system-edge` 时自动纳入未研究前置 `railgun` 的 `military-science-pack`。
fn research_closure_ingredients(
    tech: &TechState,
    target: &crate::rules::tech::Tech,
) -> IndexMap<String, f64> {
    let mut out = target.ingredients.clone();
    for prereq in research_closure_techs(tech, target).into_iter().skip(1) {
        for (pack, &amount) in &prereq.ingredients {
            out.entry(pack.clone()).or_insert(amount);
        }
    }
    out
}

/// 同一条总线上，对目标科技及其未研究常规前置闭包内的**每一项**科技都缺瓶的旧实验室，
/// 在整个研究期间实际消耗恒为 0；将其账面占用的公用科技包车道需求返还给可用余量，
/// 避免 Stage 12/14/15 重复新建红绿蓝及炼油产线。
/// 只要旧实验室能研究闭包内任一项科技（例如能研究目标科技本身，仅缺某个前置科技专用的军事瓶），
/// 研究期间仍会耗瓶，绝不回收。
#[cfg(test)]
fn reclaim_incompatible_lab_supply(
    bus: &BusState,
    target: &crate::rules::tech::Tech,
    data: &GameData,
    available: &mut IndexMap<String, f64>,
) {
    reclaim_incompatible_lab_supply_for_techs(bus, &[target], data, available);
}

fn incompatible_lab_modules_for_techs<'a>(
    bus: &'a BusState,
    closure_techs: &[&crate::rules::tech::Tech],
) -> Vec<&'a crate::geometry::bus_layout::ModuleRec> {
    if closure_techs.is_empty() {
        return Vec::new();
    }
    bus.modules
        .iter()
        .filter(|m| matches!(m.kind.as_str(), "lab_chain" | "sa_biolab"))
        .filter(|m| {
            let mut m_packs: HashSet<&str> = m
                .info
                .get("packs")
                .and_then(Json::as_array)
                .into_iter()
                .flatten()
                .filter_map(Json::as_str)
                .collect();
            if m_packs.is_empty() {
                for port in &m.ports {
                    if port.kind == "in" {
                        for item in &port.items {
                            m_packs.insert(item.as_str());
                        }
                    }
                }
            }
            closure_techs.iter().all(|t| {
                !t.ingredients.is_empty()
                    && !t
                        .ingredients
                        .keys()
                        .all(|pack| m_packs.contains(pack.as_str()))
            })
        })
        .collect()
}

fn reclaim_incompatible_lab_supply_for_techs(
    bus: &BusState,
    closure_techs: &[&crate::rules::tech::Tech],
    data: &GameData,
    available: &mut IndexMap<String, f64>,
) {
    let incompatible_labs: HashSet<&str> = incompatible_lab_modules_for_techs(bus, closure_techs)
        .into_iter()
        .map(|m| m.id.as_str())
        .collect();
    if incompatible_labs.is_empty() {
        return;
    }
    for lane in &bus.lanes {
        if lane.has_key() || lane.quota || !data.lab_inputs.contains(&lane.item) {
            continue;
        }
        let idle_demand: f64 = bus
            .taps
            .iter()
            .filter(|t| t.lane == lane.index && incompatible_labs.contains(t.module.as_str()))
            .map(|t| t.rate)
            .sum();
        if idle_demand <= 1e-6 {
            continue;
        }
        let before_spare = (lane.supply - lane.demand).max(0.0);
        let active_demand = (lane.demand - idle_demand).max(0.0);
        let after_spare = (lane.supply - active_demand).max(0.0);
        let extra = (after_spare - before_spare).max(0.0);
        if extra > 1e-6 {
            *available.entry(lane.item.clone()).or_default() += extra;
        }
    }
}

/// The packs this bus has none of that another district can spare, each with the
/// spare rate and district of its best source lane (`best` returns that source).
fn pack_imports<'a>(
    packs: impl Iterator<Item = &'a String>,
    available: &IndexMap<String, f64>,
    mut best: impl FnMut(&str) -> Option<(f64, String)>,
) -> IndexMap<String, (f64, String)> {
    packs
        .filter(|pack| available.get(*pack).copied().unwrap_or(0.0) <= 1e-6)
        .filter_map(|pack| {
            let (spare, from) = best(pack)?;
            (spare >= MIN_PACK_IMPORT).then(|| (pack.clone(), (spare, from)))
        })
        .collect()
}

fn science_pack_cycles(tech: &TechState, pack: &str) -> Vec<String> {
    let locked: HashSet<_> = tech.techs.values()
        .filter(|t| !t.researched && tech.closure(std::slice::from_ref(&t.name)).iter()
            .any(|name| tech.techs[name].ingredients.contains_key(pack)))
        .map(|t| t.name.as_str())
        .collect();
    let recipes = tech.techs.values().filter(|t| locked.contains(t.name.as_str()))
        .flat_map(|t| &t.unlocks);
    let mut blocked: Vec<_> = recipes.filter(|recipe| !tech.recipe_enabled(recipe)
        && tech.unlocking_tech(recipe).is_some_and(|name| locked.contains(name.as_str())))
        .cloned().collect();
    blocked.sort_unstable();
    blocked.dedup();
    blocked
}

/// Solid items that cannot be manufactured natively on Aquilo (no iron/copper/coal/stone)
/// and therefore arrive via interplanetary cargo ships at Aquilo's `cargo-landing-pad`.
const AQUILO_IMPORTED_SOLIDS: &[&str] = &[
    "holmium-plate",
    "low-density-structure",
    "processing-unit",
    "rocket-fuel",
    "tungsten-plate",
    "tungsten-carbide",
    "superconductor",
    "carbon-fiber",
    "refined-concrete",
    "barrel",
];

fn is_off_planet_platform_item(item: &str, surface: &str, data: &GameData) -> bool {
    let planet = crate::rules::surface_ctx::canonical_planet(surface);
    if planet == "aquilo" {
        return false;
    }
    matches!(
        item,
        "cryogenic-plant"
            | "fusion-reactor"
            | "fusion-generator"
            | "fusion-power-cell"
            | "fluoroketone-cold-barrel"
            | "railgun-turret"
    ) || (data.recipes.contains_key(item) && !data.recipe_allowed_on(item, surface))
}

fn surface_has_landing_pad(store: &crate::world::WorldStore, surface: &str) -> bool {
    store
        .with_snapshot(Some(surface), |snap| {
            snap.assets
                .assets
                .values()
                .any(|a| a.owner == "ai" && a.name == PAD)
                || snap.district_data.values().any(|blob| {
                    blob.get("bus_state")
                        .and_then(|raw| serde_json::from_value::<BusState>(raw.clone()).ok())
                        .is_some_and(|bus| {
                            bus.modules.iter().any(|m| {
                                m.kind == "landing" && m.entities.iter().any(|e| e.name == PAD)
                            })
                        })
                })
        })
        .unwrap_or(false)
}

/// Find a completed `heating_tower_power` step in an earlier plan for the same Aquilo
/// district that has no `belt_link` feeding its `"fuel"` port yet (e.g., Stage 15 Call 17
/// pre-built heating-tower power before Call 35 builds `solid-fuel-from-ammonia`).
fn find_unfed_aquilo_heating_tower(
    existing: &IndexMap<String, crate::world::PlanRecord>,
    did: &str,
) -> Option<(String, String, crate::core::Tile, i64)> {
    let mut fed: HashSet<(String, String)> = HashSet::new();
    for rec in existing.values() {
        if rec.status == "abandoned" || rec.plan.district_id != did {
            continue;
        }
        for s in &rec.plan.steps {
            if s.kind == "belt_link"
                && s.params.get("to_port").and_then(Json::as_str) == Some("fuel")
            {
                if let Some(to_step) = s.params.get("to").and_then(Json::as_str) {
                    let target_plan = s
                        .params
                        .get("_to_plan")
                        .and_then(Json::as_str)
                        .unwrap_or(rec.plan_id.as_str());
                    fed.insert((target_plan.to_string(), to_step.to_string()));
                }
            }
        }
    }
    for rec in existing.values() {
        if rec.status == "abandoned" || rec.plan.district_id != did {
            continue;
        }
        for s in &rec.plan.steps {
            if s.kind == "heating_tower_power"
                && s.status == "done"
                && !fed.contains(&(rec.plan_id.clone(), s.id.clone()))
            {
                let ports = s.params.get("_ports").and_then(Json::as_array);
                if let Some(fuel_port) = ports
                    .into_iter()
                    .flatten()
                    .find(|p| p["port"] == "fuel")
                {
                    if let (Ok(at), Some(d)) = (
                        serde_json::from_value::<crate::core::Tile>(fuel_port["at"].clone()),
                        fuel_port["d"].as_i64(),
                    ) {
                        return Some((rec.plan_id.clone(), s.id.clone(), at, d));
                    }
                }
            }
        }
    }
    None
}

fn generation_kind<'a>(power: &'a str, planet: &str, tech: &TechState, instant_research: bool) -> &'a str {
    match (power, planet) {
        ("auto", "vulcanus") => "vulcanus_acid",
        ("auto", "fulgora") => "fulgora_lightning",
        ("auto", "aquilo") if tech.recipe_enabled("fusion-reactor") => "fusion",
        ("auto", "gleba" | "aquilo") => "heating_tower",
        ("auto", "nauvis") if instant_research
            || ["solar-panel", "accumulator", SUBSTATION].iter().all(|recipe| tech.recipe_enabled(recipe)) => "solar",
        ("auto", "nauvis") => "steam",
        ("acid-neutralisation" | "acid-neutralization", _) => "vulcanus_acid",
        ("heating-tower", _) => "heating_tower",
        ("lightning", _) => "fulgora_lightning",
        _ => power,
    }
}

pub(super) fn append_power(ctx: &LogisticsContext, plan: &mut Plan, mw: f64, source: &str, mode: Option<BuildMode>) -> Result<()> {
    let data = ctx.data();
    let tech = ctx.tech();
    let surface = ctx.surface();
    let planet = crate::rules::surface_ctx::canonical_planet(&surface);
    let mode = mode.unwrap_or_else(|| ctx.perception.build_policy().0);
    let tier = Tiers {
        belt:ctx.bus_state(None).map(|b| b.belt_now()).unwrap_or_else(|| tech.best("belt",&data,None)),
        pole:tech.best("pole",&data,None),
        inserter:tech.best("inserter",&data,None),
    };
    let kind = generation_kind(source, &planet, &tech, mode == BuildMode::Instant && ctx.settings().instant_research);
    let mut builder = Compiler {
        data,tech,bus:None,plan:plan.clone(),tier,available:IndexMap::new(),mine:mode != BuildMode::Ghost,
        modules:"none".into(),meters:false,beacons:false,assembler:String::new(),furnace:String::new(),
        surface,recipe_overrides:IndexMap::new(),exclude_recipes:vec![], instant_research: false,
        has_landing_pad: false,
    };
    builder.power(mw,kind)?;
    *plan = builder.plan;
    Ok(())
}

/// How old the cached research state may be when a plan is compiled.
const TECH_MAX_AGE_S: f64 = 5.0;

pub(crate) fn plan(ctx: &LogisticsContext, goal: &str, spec: &Json) -> Result<Json> {
    ctx.perception.refresh_tech_if_stale(TECH_MAX_AGE_S)?;
    let surf = ctx.surface();
    let store = district::store(ctx)?;
    let _lease = store.lock_game_mutation(Some(&surf))?;
    plan_locked(ctx, goal, spec, None)
}

fn try_overflow_to_new_district(
    ctx: &LogisticsContext,
    store: &crate::world::WorldStore,
    surf: &str,
    from_did: &str,
    goal: &str,
    spec: &Json,
) -> Result<Option<Json>> {
    let prev_active = ctx.active_district_id();
    let base = from_did.strip_prefix("bus-").unwrap_or(from_did);
    let mut reused_tried = false;

    for n in 2..=32u32 {
        let cand = district::district_id(&format!("{base}-{n}"))?;
        let created_new = match ctx.bus_state(Some(&cand)) {
            Some(bus) if !bus.modules.is_empty() => continue,
            Some(_) => {
                if reused_tried {
                    continue;
                }
                reused_tried = true;
                false
            }
            None => {
                let branch_owner = ctx.with_district(&cand);
                if district::init(&branch_owner, None, &[], &IndexMap::new(), None).is_err() {
                    return Ok(None);
                }
                true
            }
        };

        let mut overflow_spec = spec.clone();
        if let Some(obj) = overflow_spec.as_object_mut() {
            obj.insert("district".into(), json!(cand));
            obj.insert("reuse".into(), json!(false));
        }

        match plan_locked(ctx, goal, &overflow_spec, Some(from_did)) {
            Ok(out) => {
                if !created_new && ctx.active_district_id() != cand {
                    let mut tx = WorldTransaction::new(format!("overflow_switch:{cand}"));
                    tx.set_active_district = Some(cand.clone());
                    store.commit(&tx, Some(surf))?;
                }
                return Ok(Some(out));
            }
            Err(_) => {
                if created_new {
                    let mut rollback = WorldTransaction::new(format!("rollback_overflow:{cand}"));
                    rollback.release_districts.push(cand.clone());
                    rollback.remove_district_data.push(cand);
                    rollback.set_active_district = Some(prev_active.clone());
                    let _ = store.commit(&rollback, Some(surf));
                    return Ok(None);
                }
            }
        }
    }
    Ok(None)
}

fn plan_locked(
    ctx: &LogisticsContext,
    goal: &str,
    spec: &Json,
    overflow_from: Option<&str>,
) -> Result<Json> {
    let surf = ctx.surface();
    let store = district::store(ctx)?;
    let data = ctx.data();
    let tech = ctx.tech();
    let existing = store.plans(Some(&surf))?;
    let macro_goal = matches!(goal,"power"|"smelting"|"module");
    let signature = json!({"goal":goal,"spec":spec});
    if macro_goal {
        if let Some(pending) = existing.values().find(|record| !matches!(record.status.as_str(), "done" | "abandoned")
            && (goal != "power" || record.plan.district_id == ctx.active_district_id())
            && record.plan.steps.iter().any(|step| step.params.get("_macro_request") == Some(&signature)))
        {
            return Ok(pending.plan.brief());
        }
    }
    let mall = if goal == "mall" {
        if spec["tier"] != "bus" {
            return Err(Error::Value("总线建材街编译器需要 bus 档位".into()));
        }
        if let Some(previous) = existing.values().find(|record| record.product == "mall:bus" && record.status != "abandoned") {
            return Err(Error::Command(format!("已有建材街计划 {}，用 execute_plan 继续", previous.plan_id)));
        }
        Some(super::mall::depot(spec, &data, &tech)?)
    } else {
        None
    };
    let power_mode = spec["build_mode"]
        .as_str()
        .and_then(BuildMode::parse)
        .unwrap_or_else(|| ctx.perception.build_policy().0);
    let instant_research = power_mode == BuildMode::Instant && ctx.settings().instant_research;
    let platform_starter = goal == "platform" && tech.techs.contains_key("space-platform")
        && !tech.researched("space-platform") && !instant_research;
    let platform = if goal == "platform" {
        let planet = crate::rules::surface_ctx::canonical_planet(&surf);
        if planet == "space-platform" {
            return Err(Error::Command("请先切换到行星表面再规划平台补给站".into()));
        }
        let layout = spec["layout"].as_str().unwrap_or("basic");
        let horizon = spec["horizon_s"].as_f64().unwrap_or(3600.0);
        let robots = spec["robots"].as_i64().unwrap_or(10);
        Some(if platform_starter {
            prepare_starter_ground_supply(layout, horizon, robots, &planet)?
        } else {
            prepare_ground_supply(layout, horizon, robots, &planet, &data)?
        })
    } else {
        None
    };
    let reuse = mall.is_none() && spec["reuse"].as_bool().unwrap_or(true);
    let power = if goal == "power" {
        spec["kind"].as_str().unwrap_or("auto")
    } else {
        spec["power"].as_str().unwrap_or("steam")
    };
    let planet = crate::rules::surface_ctx::canonical_planet(&surf);
    let power = generation_kind(power, &planet, &tech, instant_research);
    let lab_tech = if goal == "research" {
        let name = spec["tech"].as_str().unwrap();
        Some(
            tech.techs
                .get(name)
                .filter(|tech| {
                    !tech.researched && tech.seconds > 0.0 && !tech.ingredients.is_empty()
                })
                .ok_or_else(|| Error::Command(format!("科技 {name} 不可排入实验室计划")))?
                .clone(),
        )
    } else {
        None
    };
    let product = match goal {
        "research" => spec["tech"].as_str().unwrap().to_string(),
        "power" => "power".into(),
        "nuclear" => "nuclear".into(),
        "mall" => "mall:bus".into(),
        "platform" => format!("platform:{}{}", spec["layout"].as_str().unwrap_or("basic"),
            if platform_starter { ":starter" } else { "" }),
        "smelting" => match spec["resource"].as_str().unwrap() {
            "iron-ore" => "iron-plate",
            "copper-ore" => "copper-plate",
            "stone" => "stone-brick",
            item => item,
        }
        .to_string(),
        _ => spec["product"].as_str().unwrap().to_string(),
    };
    let mut form_reason = None;
    if goal == "production" && product == super::starter_line::RED {
        match super::starter_line::plan(ctx, spec, &existing, power_mode)? {
            Ok(out) => return Ok(out),
            Err(reason) => form_reason = Some(reason),
        }
    } else if spec["form"] == "compact" {
        return Err(Error::Command("小产线只支持母星红瓶".into()));
    }
    let closure_ingredients: IndexMap<String, f64> = lab_tech
        .as_ref()
        .map(|target| research_closure_ingredients(&tech, target))
        .unwrap_or_default();
    let packs: Vec<String> = closure_ingredients.keys().cloned().collect();
    if goal == "research" {
        if let Some(out) = super::starter_line::research(ctx, &existing, &packs, &product, spec)? {
            return Ok(out);
        }
    }
    let head = if goal == "smelting" {
        store.with_snapshot(Some(&surf),|snap| super::lane_selection::starved_lanes(snap,Some(&product),None).into_iter().next())?
    } else { None };
    let did = if let Some(target) = &head {
        target.district_id.clone()
    } else if mall.is_some() {
        district::district_id(&format!("mall-{}", new_plan(ctx, "", 0.0, &existing).id))?
    } else if platform.is_some() || goal == "power" {
        ctx.active_district_id()
    } else if let Some(name) = spec["district"].as_str() {
        let id = district::district_id(name)?;
        if ctx.bus_state(Some(&id)).is_none() {
            return Err(Error::Command(format!("当前地表找不到工业区 {id}")));
        }
        id
    } else {
        district::select(ctx, &product, &packs, reuse)
    };
    let owner = ctx.with_district(&did);
    let (bus, delta) = if mall.is_some() {
        let (bus, tx) = district::stage_mall_bus(&owner)?;
        (Some(bus.state), Some(tx))
    } else {
        (owner.bus_state(None), None)
    };
    if platform.is_some() && !bus.as_ref().is_some_and(|b| {
        b.modules.iter().any(|m| m.kind == "silo" && m.entities.iter().any(|e| e.name == "rocket-silo"))
    }) {
        return Err(Error::Command("请先在当前领地建好 AI 火箭发射井".into()));
    }
    if let Some(supply) = platform.as_ref().filter(|_| platform_starter) {
        if let Some(previous) = existing.values().find(|record| record.product == product
            && record.plan.district_id == did && record.status != "abandoned")
        {
            let mut out = previous.plan.brief();
            out["launch_phase"] = json!("starter");
            out["bill"] = json!(supply.bill);
            out["rockets"] = json!(supply.rockets);
            return Ok(out);
        }
    }
    let tier = Tiers {
        belt: bus
            .as_ref()
            .map(|b| b.belt_now())
            .unwrap_or_else(|| tech.best("belt", &data, None)),
        inserter: if mall.is_some() { "inserter".into() } else { tech.best("inserter", &data, None) },
        pole: tech.best("pole", &data, None),
    };
    let rate = match goal {
        "power" | "nuclear" => spec["target_mw"].as_f64().unwrap(),
        "smelting" => data.belts[&tier.belt].items_per_s * spec["target_belts"].as_f64().unwrap(),
        "module" => spec["target_rate"]
            .as_f64()
            .or_else(|| spec["rate"].as_f64())
            .unwrap_or(1.0),
        "research" => 1.0,
        "platform" | "mall" => 0.0,
        _ => spec["rate"].as_f64().unwrap(),
    };
    if goal == "production"
        && existing.values().any(|record| {
            record.product == product && record.status != "abandoned"
                && (spec["allow_duplicate"] != true || record.status != "done")
        })
    {
        let ids = existing
            .values()
            .filter(|record| record.product == product && record.status != "abandoned")
            .map(|p| p.plan_id.as_str())
            .collect::<Vec<_>>();
        return Err(Error::Command(format!(
            "已有 {product} 计划 {}；请续跑，确认废弃时先用 abandon_plan",
            ids.join("、")
        )));
    }
    let plan = new_plan(&owner, &product, rate, &existing);
    let meters = tech.researched("circuit-network") || instant_research;
    let has_landing_pad = surface_has_landing_pad(store, &surf);
    let furnace_choice = default_electric_furnace(&owner, &tech, &data, &surf, goal, &product, rate, spec);
    let picked_electric = furnace_choice == Ok(true);
    let spec_eff = if furnace_choice == Ok(true) {
        let mut eff = spec.clone();
        eff["furnace"] = json!(ELECTRIC_FURNACE);
        eff
    } else {
        spec.clone()
    };
    let mut compiler = Compiler {
        data,
        tech,
        bus,
        plan,
        tier,
        available: IndexMap::new(),
        mine: spec["mine"].as_bool().unwrap_or(!matches!(goal,"smelting"|"module")),
        modules: spec["modules"].as_str().unwrap_or("none").into(),
        meters,
        beacons: spec["beacons"] == true,
        assembler: String::new(),
        furnace: String::new(),
        surface: surf.clone(),
        recipe_overrides: IndexMap::new(),
        exclude_recipes: Vec::new(),
        instant_research,
        has_landing_pad,
    };
    compiler.configure(&spec_eff, &owner, reuse)?;
    if let Err(why) = furnace_choice {
        compiler.plan.warnings.push(why);
    }
    if let (true, Some(tech_data), Some(bus)) = (reuse, lab_tech.as_ref(), compiler.bus.as_ref()) {
        let closure_techs = research_closure_techs(&compiler.tech, tech_data);
        reclaim_incompatible_lab_supply_for_techs(
            bus,
            &closure_techs,
            &compiler.data,
            &mut compiler.available,
        );
    }
    let local_available = compiler.available.clone();
    let mut planned_labs: i64 = 0;
    let mut research_packs: Option<HashSet<String>> = None;
    let mut pack_rates = None;
    let mut platform_imported: Vec<String> = Vec::new();
    let existing_unfed_ht = if planet == "aquilo" && power == "heating_tower" {
        find_unfed_aquilo_heating_tower(&existing, &did)
    } else {
        None
    };
    if let Some(tech_data) = lab_tech {
        research_packs = Some(closure_ingredients.keys().cloned().collect());
        // Packs this bus has none of, but another district already makes with lanes
        // to spare: bring them in on an imported lane instead of building a second
        // production chain (which used to strand a finished blue chain with no labs).
        let imports = if spec["import"].as_bool().unwrap_or(true) {
            lab_pack_imports(&mut compiler, ctx, &surf, &did, closure_ingredients.keys())?
        } else {
            IndexMap::new()
        };
        let explicit = spec["labs"].as_i64();
        let ingredients = &closure_ingredients;
        let consumption = compiler.data.machine_of(compiler.research_lab(packs.len()))
            .map_or(1.0, |lab| lab.speed * lab.science_drain);
        let supplied = ingredients
            .iter()
            .all(|(item, _)| compiler.available.get(item).copied().unwrap_or(0.0) > 1e-6);
        let capacity = ingredients
            .iter()
            .map(|(p, n)| {
                compiler.available.get(p).copied().unwrap_or_default() * tech_data.seconds / (n * consumption)
            })
            .fold(f64::INFINITY, f64::min);
        let labs = explicit.unwrap_or_else(|| {
            if supplied {
                (capacity + 1e-6).floor().clamp(1.0, 24.0) as i64
            } else {
                6
            }
        });
        planned_labs = labs;
        let rates: IndexMap<String, f64> = ingredients
            .iter()
            .map(|(p, n)| (p.clone(), consumption * n * labs as f64 / tech_data.seconds))
            .collect();
        if explicit.is_none() && supplied {
            compiler
                .plan
                .warnings
                .push(format!("按现有科技包流率配置 {labs} 台研究中心"));
        } else if explicit.is_none() {
            compiler.plan.warnings.push(format!(
                "缺少科技包来源，按 {labs} 台研究中心编排并补齐短缺"
            ));
        }
        for (pack, rate) in &rates {
            let shortage = rate - compiler.available.get(pack).copied().unwrap_or_default();
            let off_planet = is_off_planet_science_pack(pack)
                && !compiler.data.recipe_allowed_on(pack, &surf);
            if let Some((imported, from)) = imports.get(pack) {
                if shortage > 1e-6 {
                    compiler.plan.warnings.push(format!(
                        "{pack} 只能从 {from} 引入 {}/s，{labs} 台研究中心满速要 {}/s，研究会慢一些",
                        fmt_g(*imported, 3), fmt_g(*rate, 3)
                    ));
                }
            } else if off_planet {
                let current_supply: f64 = compiler.bus.as_ref().map_or(0.0, |b| {
                    b.lanes
                        .iter()
                        .filter(|l| l.item == *pack && !l.has_key())
                        .map(|l| l.supply)
                        .sum()
                });
                if current_supply <= 1e-6 {
                    return Err(Error::Command(format!(
                        "{pack} 为外星/轨道科技包，无法在 {planet} 生产且当前总线没有其车道；请先通过 space_ops(action='setup_route') 运回并接入着陆台总线"
                    )));
                }
                if shortage > 1e-6 {
                    compiler.plan.warnings.push(format!(
                        "{pack} 为外星/轨道科技包，按当前着陆台总线供给 {}/s 接入 {labs} 台研究中心（满速需 {}/s），不在 {planet} 另建产线",
                        fmt_g(current_supply, 3), fmt_g(*rate, 3)
                    ));
                }
            } else if shortage > (rate * 0.005).max(1e-4) && !(explicit.is_none() && supplied) {
                compiler.production(pack, shortage, false)?;
            }
        }
        push_imports(&mut compiler, &imports);
        let no_new_bus_prod = !compiler.plan.steps.iter().any(step_takes_bus_slot);
        let lab_idx = compiler.plan.steps.len();
        // Perishable agricultural science scales science value proportionally with freshness;
        // scale the receiving lab chain to 32 labs without inflating upstream non-perishable pack
        // manufacturing so each 700-pack shipment drains in ~6-7 min instead of aging on the belt.
        let lab_count = if packs.iter().any(|p| p == "agricultural-science-pack") && labs < 32 {
            32
        } else {
            labs
        };
        compiler.labs(lab_count, packs.clone(), rates.clone())?;
        if reuse && no_new_bus_prod {
            let new_lab_width = compiler
                .plan
                .steps
                .get(lab_idx)
                .and_then(|s| production::layout(&s.kind, &json!(s.params), &compiler.data).ok())
                .map(|lay| bus_module_size(&crate::geometry::bus_layout::normalize(&lay)).0)
                .unwrap_or(i64::MAX);
            let retire_id = compiler.bus.as_ref().and_then(|bus| {
                let closure_techs = research_closure_techs(&compiler.tech, &tech_data);
                let bus_right = bus
                    .modules
                    .iter()
                    .map(|m| m.x + m.width)
                    .max()
                    .unwrap_or(bus.end_x)
                    .max(bus.end_x);
                let mut candidates = incompatible_lab_modules_for_techs(bus, &closure_techs);
                candidates.sort_by_key(|m| m.x);
                candidates
                    .into_iter()
                    .find(|m| {
                        bus_right > m.x + m.width + 64
                            && m.width + (bus.slot_gap - bus.slot_gap.min(3)) * 2 >= new_lab_width
                            && packs.iter().all(|pack| {
                                bus.lanes
                                    .iter()
                                    .filter(|l| l.item == *pack && !l.has_key())
                                    .map(|l| l.fc)
                                    .min()
                                    .is_none_or(|fc| m.x >= fc + 2)
                            })
                    })
                    .map(|m| m.id.clone())
            });
            if let Some(old_id) = retire_id {
                let mut retire = PlanStep::new(
                    "s0-retire-labs",
                    "demolish_module",
                    &format!("拆除旧研究中心 {old_id} 腾出总线原位"),
                );
                retire.params = district::map(json!({
                    "district_id": did,
                    "module_id": old_id,
                }));
                if let Some(lab_step) = compiler.plan.steps.get_mut(lab_idx) {
                    lab_step.needs.push(retire.id.clone());
                }
                compiler.plan.steps.insert(lab_idx, retire);
            }
        }
        let mut queue = PlanStep::new("queue-research", "research", &format!("排队研究 {product}"));
        queue.params.insert("techs".into(), json!([product]));
        compiler.plan.steps.insert(0, queue);
        pack_rates = Some(rates);
    } else if goal == "power" {
        compiler.power(rate, power)?;
    } else if goal == "nuclear" {
        compiler.nuclear(rate, spec)?;
    } else if let Some((depot, notes)) = &mall {
        compiler.plan.warnings.extend(notes.iter().cloned());
        compiler.mall_depot(depot.clone())?;
    } else if let Some(platform) = &platform {
        let reserve_landing = if platform.exports.is_empty() {
            false
        } else {
            let report = owner.bridge().call("landing_pads", json!({"surface":surf}))?;
            if !report["pads"].is_array() && !report["pads"].is_object() {
                return Err(Error::Command("无法确认本星球已有的货运着陆台".into()));
            }
            if report.list_of("pads").is_empty() && report["pads"].as_object().is_none_or(|p| p.is_empty()) {
                true
            } else {
                let owned_locally = compiler.bus.as_ref().is_some_and(|b| {
                    b.modules.iter().any(|m| m.kind == "landing" && m.entities.iter().any(|e| e.name == PAD))
                });
                compiler.plan.warnings.push(if owned_locally {
                    "已有本领地 AI 货运着陆台，不再重复规划".into()
                } else {
                    "本星球已有货运着陆台，未重复规划；请确认现有着陆台请求和卸货".into()
                });
                false
            }
        };
        platform_imported = compiler.platform_depot(platform, reserve_landing)?;
    } else {
        let aquilo_no_power = {
            let budget = owner.perception.power_budget(None);
            budget.is_object() && power_capacity_w(&budget, &compiler.data, Some(&surf)) <= 0.0
        };
        let aquilo_needs_fuel = existing_unfed_ht.is_some()
            && compiler.available.get("solid-fuel").copied().unwrap_or(0.0) < 2.0
            && product == "cryogenic-science-pack";
        let aquilo_heating_power = crate::rules::surface_ctx::canonical_planet(&surf) == "aquilo"
            && power == "heating_tower"
            && (aquilo_no_power || aquilo_needs_fuel);
        if aquilo_heating_power {
            let mut demands = IndexMap::new();
            demands.insert(product.clone(), rate);
            if compiler.data.recipes.contains_key("solid-fuel-from-ammonia") {
                demands.entry("solid-fuel".into()).and_modify(|r| *r += 2.20).or_insert(2.20);
            }
            if compiler.data.recipes.contains_key("ice-melting") {
                demands.entry("water".into()).and_modify(|r| *r += 22.0).or_insert(22.0);
            }
            compiler.production_rates(&product, rate, true, Some(&demands))?;
        } else {
            compiler.production(&product, rate, true)?;
        }
        let labs = spec["labs"].as_i64().unwrap_or(0);
        if labs > 0 && compiler.data.lab_inputs.contains(&product) {
            planned_labs = labs;
            production_labs(&mut compiler, ctx, &surf, &did, &product, rate, labs)?;
        }
    }
    if matches!(goal, "production" | "research") {
        compiler.reconnect_farm_seeds();
        compiler.finish_chemistry(&product)?;
        compiler.append_vulcanus_stone_buffer(&product)?;
    }
    if matches!(goal,"smelting"|"module") {
        compiler.single_module(&product,head.as_ref())?;
    }
    if picked_electric {
        if let Some(why) = electric_furnace_shortfall(&owner, &compiler.data, &surf, &compiler.plan) {
            compiler.plan.warnings.push(why);
        }
    }
    if !matches!(goal, "power" | "nuclear" | "smelting" | "module") {
        let budget = owner.perception.power_budget(None);
        if budget.is_object()
            && power_capacity_w(&budget, &compiler.data, Some(&surf)) <= 0.0
            && !compiler.plan.steps.is_empty()
        {
            let last = compiler.plan.steps.len();
            compiler.power((compiler.plan.power_kw / 1000.0).max(1.8), power)?;
            let added = compiler.plan.steps.len() - last;
            compiler.plan.steps.rotate_right(added);
            if crate::rules::surface_ctx::canonical_planet(&surf) == "aquilo"
                && power == "heating_tower"
                && compiler.plan.steps.iter().any(|s| s.outputs.contains_key("solid-fuel"))
            {
                if let Some(power_step) = compiler.plan.steps.first().filter(|s| s.kind == "heating_tower_power") {
                    let power_id = power_step.id.clone();
                    let fuel_rate = 2.20;
                    let fuel_spec = json!({
                        "item": "solid-fuel",
                        "rate": fuel_rate,
                        "belt": compiler.tier.belt,
                        "pole": compiler.tier.pole,
                        "aquilo_heat": true,
                    });
                    let export_id = format!("{power_id}-fuel-export");
                    let mut export = PlanStep::new(&export_id, "bus_export", "从总线导出加热塔固体燃料");
                    export.params = district::map(fuel_spec.clone());
                    export.inputs.insert("solid-fuel".into(), fuel_rate);
                    export.needs = compiler
                        .plan
                        .steps
                        .iter()
                        .filter(|s| s.outputs.contains_key("solid-fuel"))
                        .map(|s| s.id.clone())
                        .collect();
                    let export_lay = production::layout("bus_export", &fuel_spec, &compiler.data)?;
                    compiler.add(export, export_lay, &[]);
                    // Use yellow transport-belt (15/s >> 2.2/s) so zero-power burner-inserters
                    // on distributed Aquilo bus boosters reliably grab moving solid-fuel.
                    let fuel_line_belt = if compiler.data.belts.contains_key("transport-belt") {
                        "transport-belt"
                    } else {
                        compiler.tier.belt.as_str()
                    };
                    let mut link = belt_link_for(
                        &format!("{power_id}-fuel-line"),
                        &export_id,
                        "out",
                        &power_id,
                        "fuel",
                        fuel_line_belt,
                    );
                    if !link.needs.contains(&power_id) {
                        link.needs.push(power_id);
                    }
                    compiler.plan.steps.push(link);
                }
            }
        }
        // When an earlier plan in this Aquilo district (e.g., Stage 15 Call 17) pre-built
        // `heating_tower_power` without a permanent solid-fuel feed, link this plan's
        // newly produced `solid-fuel` directly into that heating tower's `"fuel"` port.
        if crate::rules::surface_ctx::canonical_planet(&surf) == "aquilo"
            && power == "heating_tower"
            && !compiler.plan.steps.iter().any(|s| s.kind == "heating_tower_power")
            && compiler.plan.steps.iter().any(|s| s.outputs.contains_key("solid-fuel"))
        {
            if let Some((ht_plan_id, ht_step_id, ht_at, ht_dir)) = &existing_unfed_ht {
                let fuel_rate = 2.20;
                let fuel_spec = json!({
                    "item": "solid-fuel",
                    "rate": fuel_rate,
                    "belt": compiler.tier.belt,
                    "pole": compiler.tier.pole,
                    "aquilo_heat": true,
                });
                let export_id = format!("{ht_step_id}-fuel-export");
                let mut export = PlanStep::new(&export_id, "bus_export", "从总线导出既有加热塔固体燃料");
                export.params = district::map(fuel_spec.clone());
                export.inputs.insert("solid-fuel".into(), fuel_rate);
                export.needs = compiler
                    .plan
                    .steps
                    .iter()
                    .filter(|s| s.outputs.contains_key("solid-fuel"))
                    .map(|s| s.id.clone())
                    .collect();
                let export_lay = production::layout("bus_export", &fuel_spec, &compiler.data)?;
                compiler.add(export, export_lay, &[]);
                let fuel_line_belt = if compiler.data.belts.contains_key("transport-belt") {
                    "transport-belt"
                } else {
                    compiler.tier.belt.as_str()
                };
                let mut link = belt_link_for(
                    &format!("{ht_step_id}-fuel-line"),
                    &export_id,
                    "out",
                    ht_step_id,
                    "fuel",
                    fuel_line_belt,
                );
                link.params.insert("_to_plan".into(), json!(ht_plan_id));
                link.params.insert("_to_at".into(), json!([ht_at.0, ht_at.1]));
                link.params.insert("_to_dir".into(), json!(ht_dir));
                // Target heating_tower_power is already completed in ht_plan_id; only wait on export_id.
                link.needs.retain(|dep| dep == &export_id);
                compiler.plan.steps.push(link);
            }
        }
    }
    if !macro_goal {
        super::fluid_step::append_surface_feeds(&mut compiler.plan,&surf,&compiler.data,compiler.mine)?;
        let reuses_demolished_slot = compiler
            .plan
            .steps
            .iter()
            .any(|s| s.kind == "demolish_module")
            && compiler
                .plan
                .steps
                .iter()
                .filter(|s| step_takes_bus_slot(s))
                .all(|s| matches!(s.kind.as_str(), "lab_chain" | "sa_biolab"));
        if !reuses_demolished_slot {
            if let Some(bus) = &compiler.bus {
                super::terrain::add_by_bus(&owner, &mut compiler.plan, bus, instant_research)?;
            }
        }
    }
    let required: Vec<_> = compiler
        .plan
        .steps
        .iter()
        .flat_map(|s| s.research.iter().cloned())
        .collect();
    if macro_goal {
        compiler.plan.product = format!("direct:{goal}:{product}");
        if let Some(step) = compiler.plan.steps.first_mut() {
            step.params.insert("_macro_request".into(),signature);
        }
    }
    compiler.plan.research = compiler.tech.path_for_techs(&required);
    if !compiler.plan.research.techs.is_empty() && goal != "research" {
        let mut step = PlanStep::new("research", "research", "排队前置科技");
        step.params
            .insert("techs".into(), json!(compiler.plan.research.techs));
        compiler.plan.steps.insert(0, step);
    }
    if matches!(goal, "production" | "research" | "platform") && spec["allow_partial"] != true {
        if let Some(bus) = &compiler.bus {
            if let Err(room_err) = check_room(&owner, &did, bus, &compiler.plan, &compiler.data, platform.is_some()) {
                let can_overflow = overflow_from.is_none()
                    && goal == "production"
                    && compiler.mine
                    && platform.is_none()
                    && mall.is_none()
                    && !bus.modules.is_empty();
                if can_overflow {
                    if let Some(overflow_out) =
                        try_overflow_to_new_district(ctx, store, &surf, &did, goal, spec)?
                    {
                        return Ok(overflow_out);
                    }
                }
                return Err(room_err);
            }
        }
    }
    apply_science_guard(
        &owner,
        goal,
        &product,
        spec,
        &mut compiler,
        &local_available,
        planned_labs,
        research_packs.as_ref(),
    )?;
    if goal == "production"
        && matches!(
            product.as_str(),
            "gun-turret" | "laser-turret" | "flamethrower-turret" | "artillery-turret" | "stone-wall"
        )
        && !crate::rules::surface_ctx::is_platform_surface(&surf)
        && super::defense::enemies_absent(&owner, &surf, None, 400.0).is_some()
    {
        compiler.plan.warnings.push(
            "提示：本局没有敌人，不需要陆地防御（若用于太空平台小行星防御或军事科技包请忽略）".into(),
        );
    }
    if let Some(from_did) = overflow_from {
        compiler.plan.warnings.insert(
            0,
            format!("工业区 {from_did} 东侧空间受阻，已自动新开宽阔干地分部 {did} 并以独立产线完成规划"),
        );
    }
    let mut out = match delta {
        Some(delta) => persist_with(&owner, compiler.plan, delta)?,
        None => persist(&owner, compiler.plan)?,
    };
    if let Some(from_did) = overflow_from {
        out["overflow_from"] = json!(from_did);
    }
    if let Some(reason) = form_reason {
        out["form"] = json!("bus");
        out["reason"] = json!(reason);
    }
    if let Some(rates) = pack_rates {
        out["packs"] = json!(rates);
    }
    if let Some(platform) = platform {
        out["launch_phase"] = json!(if platform_starter { "starter" } else { "layout" });
        out["bill"] = json!(platform.bill);
        out["rockets"] = json!(platform.rockets);
        if !platform_imported.is_empty() {
            out["imported_items"] = json!(platform_imported);
        }
    }
    if let Some((depot, _)) = mall {
        let items: IndexMap<_, _> = depot.rates.iter().map(|(item, rate)| {
            (item, json!({"rate":rate,"stacks":depot.bars[item]}))
        }).collect();
        out["mall_items"] = json!(items);
        out["district"] = json!(did);
    }
    Ok(out)
}

pub(super) fn new_plan(
    ctx: &LogisticsContext,
    product: &str,
    rate: f64,
    existing: &IndexMap<String, crate::world::PlanRecord>,
) -> Plan {
    let max = existing.keys().filter_map(|id| id.strip_prefix('p')?.parse::<u64>().ok())
        .max().unwrap_or(0);
    let mut plan = Plan::new(&format!("p{}", max + 1), product, rate);
    plan.district_id = ctx.active_district_id();
    plan
}

pub(super) fn persist(ctx: &LogisticsContext, plan: Plan) -> Result<Json> {
    let tx = WorldTransaction::new(format!("save_plan:{}", plan.id));
    persist_with(ctx, plan, tx)
}

fn persist_with(ctx: &LogisticsContext, mut plan: Plan, mut tx: WorldTransaction) -> Result<Json> {
    let cap = ctx.capability_profile(None, None);
    for step in &mut plan.steps {
        let kind = match step.kind.as_str() {
            "research" => "research",
            "terrain" => "terraform",
            _ => "build_entities",
        };
        step.barrier = cap.requires_step_sync_barrier && kind != "research";
        let mut unit = ExecUnit::new(&step.id, kind);
        unit.barrier = step.barrier;
        unit.params = step.params.clone();
        plan.exec_units.push(unit);
    }
    tx.expected_plans.insert(plan.id.clone(), None);
    tx.upsert_plans.push(crate::world::PlanRecord {
        plan_id: plan.id.clone(),
        product: plan.product.clone(),
        rate: plan.rate,
        status: "planned".into(),
        pending_hooks: plan.pending_hooks.clone(),
        plan: plan.clone(),
    });
    district::store(ctx)?.commit_tx(&tx, Some(&ctx.surface()))?;
    Ok(plan.brief())
}

pub(super) fn add_layout(ctx: &LogisticsContext, plan: &mut Plan, kind: &str, title: &str, layout: Layout) -> Result<()> {
    let mut step = PlanStep::new(&format!("s{}-{kind}", plan.steps.len() + 1), kind, title);
    step.entities = layout.entities.len() as i64;
    step.bom = layout.count().into_iter().collect();
    for entity in &layout.entities {
        if let Some((ammo, n)) = &entity.ammo { *step.bom.entry(ammo.clone()).or_default() += n; }
        for module in entity.modules.iter().flatten() { *step.bom.entry(module.clone()).or_default() += 1; }
    }
    let need = ctx.tech().path_for_recipes(&step.bom.keys().cloned().collect::<Vec<_>>());
    step.research = need.techs;
    for (name,count) in &step.bom { *plan.bom.entry(name.clone()).or_default() += count; }
    if !layout.ports.is_empty() {
        step.params.insert("_relative_ports".into(), serde_json::to_value(&layout.ports)?);
    }
    step.params.insert("entities".into(), serde_json::to_value(layout.entities)?);
    step.warnings = layout.warnings;
    plan.steps.push(step);
    Ok(())
}

const ELECTRIC_FURNACE: &str = "electric-furnace";

/// Furnaces assumed for a plan whose furnace count the solver cannot estimate up front.
const UNSIZED_FURNACES: f64 = 8.0;

/// Whether a plan that names no furnace should use electric furnaces. They burn no coal,
/// so a smelting column needs no fuel belt from its own coal mine; those belts were what
/// boxed dense layouts in. `Err` says why the burner furnace stays: spare power is short.
fn default_electric_furnace(
    ctx: &LogisticsContext, tech: &TechState, data: &GameData, surf: &str, goal: &str, product: &str, rate: f64, spec: &Json,
) -> std::result::Result<bool, String> {
    let named = |key: &str| spec[key].as_str().is_some_and(|name| name != "auto");
    if named("furnace") || named("furnace_tier")
        || !matches!(goal, "production" | "research" | "smelting" | "module")
        || !data.machines.contains_key(ELECTRIC_FURNACE)
        || !tech.entity_enabled(ELECTRIC_FURNACE, data)
    {
        return Ok(false);
    }
    let per_furnace_w = data.machine_of(ELECTRIC_FURNACE).and_then(|m| m.power_w).unwrap_or(180_000.0);
    let need_w = if goal == "research" || rate <= 0.0 {
        None
    } else {
        let belt = data.belts.get(&tech.best("belt", data, None)).map_or(15.0, |b| b.items_per_s);
        let module_items: Vec<String> = data.modules.keys().filter(|item| tech.recipe_enabled(item)).cloned().collect();
        solver::calculate_production(
            product, rate, Assembler::Name(tech.best("assembler", data, None)), belt, &[], ELECTRIC_FURNACE,
            data, spec["modules"].as_str().unwrap_or("none"), &module_items, i64::from(spec["beacons"] == true),
            Some(surf), false,
        ).ok().map(|solved| {
            solved.steps.iter().filter(|step| step.machine == ELECTRIC_FURNACE).map(|step| step.power_kw * 1000.0).sum()
        })
    }.unwrap_or(per_furnace_w * UNSIZED_FURNACES);
    if need_w <= 0.0 {
        return Ok(true);
    }
    let Some(spare) = spare_power_w(ctx, data, surf) else {
        return Ok(false);
    };
    if spare >= need_w {
        return Ok(true);
    }
    Err(format!(
        "已研究 electric-furnace，但电力余量 {:.1} MW 不够这批电炉（约 {:.1} MW），本计划仍用 {}；扩建电力后再规划即可改用电炉，不用再拉煤带",
        spare.max(0.0) / 1e6, need_w / 1e6, tech.best("furnace", data, None)
    ))
}

/// Spare grid power at full load, by the same rule as the other power checks; None without a grid.
fn spare_power_w(ctx: &LogisticsContext, data: &GameData, surf: &str) -> Option<f64> {
    let budget = ctx.perception.power_budget(Some(surf));
    let capacity = if budget.is_object() { power_capacity_w(&budget, data, Some(surf)) } else { 0.0 };
    (capacity > 0.0).then(|| capacity * POWER_HEADROOM - budget["use_w"].as_f64().unwrap_or_default())
}

/// The electric furnaces the compiled plan really asks for, against spare power. The pick
/// above only estimates them, and guesses the count for research plans.
fn electric_furnace_shortfall(ctx: &LogisticsContext, data: &GameData, surf: &str, plan: &Plan) -> Option<String> {
    let need_w: f64 = plan
        .steps
        .iter()
        .filter(|s| s.params.get("furnace").and_then(Json::as_str) == Some(ELECTRIC_FURNACE))
        .map(|s| s.power_kw * 1000.0)
        .sum();
    let spare = spare_power_w(ctx, data, surf)?;
    (need_w > spare).then(|| {
        format!(
            "本计划的电炉约 {:.1} MW，电力余量只有 {:.1} MW：先 plan_factory(goal_type='power', spec={{'target_mw': {}}}) 再执行本计划",
            need_w / 1e6,
            spare.max(0.0) / 1e6,
            ((need_w - spare) / 1e6).ceil().max(1.0)
        )
    })
}

struct Compiler {
    data: Arc<GameData>,
    tech: Arc<TechState>,
    bus: Option<BusState>,
    plan: Plan,
    tier: Tiers,
    available: IndexMap<String, f64>,
    mine: bool,
    modules: String,
    meters: bool,
    beacons: bool,
    assembler: String,
    furnace: String,
    surface: String,
    recipe_overrides: IndexMap<String,String>,
    exclude_recipes: Vec<String>,
    instant_research: bool,
    has_landing_pad: bool,
}

/// Forecast the actual external input ports without constructing or committing a world plan.
/// Research packs share a compiler, while silo parts and platform cargo are separate orders.
pub(super) fn forecast_inputs(
    data: &Arc<GameData>,
    tech: &TechState,
    furnace: &str,
    goals: &IndexMap<String, f64>,
    platform: Option<&PlatformSupply>,
    basic_oil: bool,
) -> Result<Vec<(String, f64, String)>> {
    let mut future = tech.clone();
    // Project the equipment available at the corresponding scenario stage.
    for item in ["assembling-machine-2", furnace, "long-handed-inserter", "oil-refinery",
        "chemical-plant", "rocket-silo", "transport-belt", "underground-belt", "splitter"] {
        future.enabled.insert(item.into());
    }
    let mut excluded = vec!["coal-liquefaction".into(), "simple-coal-liquefaction".into()];
    if basic_oil {
        excluded.push("advanced-oil-processing".into());
    }
    let mut c = Compiler {
        data: data.clone(), tech: Arc::new(future), bus: None,
        plan: Plan::new("forecast", "nauvis", 0.), tier: Tiers::default(),
        available: IndexMap::new(), mine: true, modules: "none".into(),
        meters: true, beacons: false, assembler: "assembling-machine-2".into(),
        furnace: furnace.into(), surface: "nauvis".into(), recipe_overrides: IndexMap::new(),
        exclude_recipes: excluded, instant_research: false, has_landing_pad: false,
    };
    // The first silo in both campaign ledgers uses gas-based solid fuel.
    // Do not let bundled recipe ordering substitute a light-oil line here.
    if goals.contains_key("rocket-part") && data.recipes.contains_key("solid-fuel-from-petroleum-gas") {
        c.recipe_overrides.insert("solid-fuel".into(), "solid-fuel-from-petroleum-gas".into());
    }
    for (product, rate) in goals {
        c.production(product, *rate, product == "rocket-part")?;
    }
    if let Some(cargo) = platform {
        c.platform_depot(cargo, false)?;
    }
    let mut inputs = vec![];
    for step in &c.plan.steps {
        for port in &step.external {
            let Some(name) = port["port"].as_str().filter(|s| s.starts_with("in")) else {
                continue;
            };
            let key = format!("{}:{name}", step.id);
            let items = port.list_of("items");
            if items.len() == 1 {
                if let (Some(item), Some(rate)) = (items[0].as_str(), port["rate"].as_f64()) {
                    inputs.push((item.into(), rate, key));
                }
            } else {
                // The compact plan omits the per-item split of a mixed ore/fuel belt.
                let layout = production::layout(&step.kind, &json!(step.params), data)?;
                let p = layout.ports.into_iter().find(|p| p.name == name)
                    .ok_or_else(|| Error::Command(format!("找不到供料端口 {name}")))?;
                inputs.extend(p.split.into_iter().map(|(item,rate)|(item,rate,key.clone())));
            }
        }
    }
    Ok(inputs)
}

impl Compiler {
    fn configure(&mut self, spec: &Json, owner: &LogisticsContext, reuse: bool) -> Result<()> {
        if let Some(rate) = spec["belt_tier"].as_f64() {
            self.tier.belt = self.data.belt_by_throughput(rate)?;
        }
        let machine = &spec["machine_tier"];
        self.assembler = if let Some(assembly) = machine.as_str() {
            if let Ok(tier) = assembly.parse::<i64>() {
                format!("assembling-machine-{tier}")
            } else {
                assembly.into()
            }
        } else if let Some(speed) = machine.as_f64() {
            solver::assembler_by_speed(speed)
                .ok_or_else(|| Error::Value("无效的组装机速度".into()))?
                .into()
        } else {
            self.tech.best("assembler", &self.data, None)
        };
        self.furnace = spec["furnace"]
            .as_str()
            .or_else(|| spec["furnace_tier"].as_str())
            .filter(|name| *name != "auto")
            .map(str::to_owned)
            .unwrap_or_else(|| self.tech.best("furnace", &self.data, None));
        let planet = crate::rules::surface_ctx::canonical_planet(&self.surface);
        if spec["furnace"].is_null() && spec["furnace_tier"].is_null()
            && (self.beacons || self.modules!="none" || matches!(planet.as_str(), "aquilo" | "gleba"))
            && self.tech.recipe_enabled("electric-furnace")
            && self.data.machines.contains_key("electric-furnace")
        {
            self.furnace="electric-furnace".into();
        }
        let fuel = match spec["solid_fuel"].as_str() {
            Some("light") => Some("solid-fuel-from-light-oil"),
            Some("heavy") => Some("solid-fuel-from-heavy-oil"),
            Some("gas") if !matches!(planet.as_str(), "aquilo" | "fulgora") => {
                Some("solid-fuel-from-petroleum-gas")
            }
            _ => None,
        };
        if let Some(fuel) = fuel.filter(|name| self.data.recipes.contains_key(*name)) {
            self.recipe_overrides.insert("solid-fuel".into(), fuel.into());
        }
        match spec["oil_source"].as_str() {
            Some("coal") => self.exclude_recipes.extend(["basic-oil-processing".into(), "advanced-oil-processing".into()]),
            Some("crude") if crate::rules::surface_ctx::canonical_planet(&self.surface) == "nauvis" => {
                self.exclude_recipes.extend(["coal-liquefaction".into(), "simple-coal-liquefaction".into()]);
            }
            _ => {}
        }
        self.plan.tiers = IndexMap::from([
            ("belt".into(), self.tier.belt.clone()),
            ("pole".into(), self.tier.pole.clone()),
            ("inserter".into(), self.tier.inserter.clone()),
            ("assembler".into(), self.assembler.clone()),
            ("furnace".into(), self.furnace.clone()),
        ]);
        if !reuse {
            return Ok(());
        }
        if let Some(bus) = &self.bus {
            let measured = if spec["measure"].as_bool().unwrap_or(true) && !bus.lanes.is_empty() {
                lane_measure::measure(owner).ok()
            } else {
                None
            };
            for lane in &bus.lanes {
                if lane.has_key() || lane.quota {
                    continue;
                }
                let theoretical = (lane.supply - lane.demand).max(0.0);
                let available = measured
                    .as_ref()
                    .and_then(|m| m.get(&lane.index))
                    .and_then(|m| m.spare)
                    .map_or(theoretical, |measured| measured.min(theoretical));
                *self.available.entry(lane.item.clone()).or_default() += available;
            }
        }
        Ok(())
    }

    fn production(&mut self, product: &str, rate: f64, final_output: bool) -> Result<()> {
        let planet = crate::rules::surface_ctx::canonical_planet(&self.surface);
        if product == "crude-oil" && self.mine && super::fluid_step::local_source(&self.surface, product, &self.data) {
            return self.crude_oil_source(rate, false);
        }
        if planet == "gleba" && matches!(product,"yumako"|"jellynut"|"wood") {
            return self.farm(product,rate,final_output);
        }
        if planet == "fulgora" && scrap_source(product).is_some() {
            return self.scrap_sources(&IndexMap::from([(product.into(),rate)]));
        }
        if planet == "nauvis" && product == planetary::EGG && self.data.sizes.contains_key("captive-biter-spawner") {
            return self.captive(rate,final_output);
        }
        self.production_rates(product, rate, final_output, None)
    }

    fn single_module(&mut self, product: &str, head: Option<&super::lane_selection::StarvedLane>) -> Result<()> {
        let mut missing=vec![];
        self.plan.steps.retain(|step| {
            let main=step.item.as_deref() == Some(product)
                || (step.kind=="chemical_cell" && step.outputs.contains_key(product))
                || (step.kind=="silo" && product=="rocket-part");
            if !main { missing.push(step.title.clone()); }
            main
        });
        let [first, ..]=self.plan.steps.as_mut_slice() else {
            return Err(Error::Command(format!("没有可用的 {product} 制造模板")));
        };
        first.params.insert("_upstream_missing".into(),json!(missing));
        let head_plan=if let Some(target)=head.filter(|_|first.kind=="smelting") {
            first.kind="head_smelting".into();
            let mut link=PlanStep::new("head-feed","head_feed","将冶炼出口接到等料车道的西端");
            link.params.insert("source".into(),json!(first.id));
            link.params.insert("lane".into(),json!(target.lane));
            link.params.insert("port".into(),json!(target.port_id));
            link.params.insert("item".into(),json!(target.item));
            link.needs.push(first.id.clone());
            Some(link)
        } else {None};
        let ids:HashSet<_>=self.plan.steps.iter().map(|s|s.id.clone()).collect();
        self.plan.bom.clear();
        self.plan.power_kw=0.0;
        for step in &mut self.plan.steps {
            step.needs.retain(|id|ids.contains(id));
            for (item,count) in &step.bom { *self.plan.bom.entry(item.clone()).or_default()+=count; }
            self.plan.power_kw+=step.power_kw;
        }
        if let Some(link)=head_plan { self.plan.steps.push(link); }
        Ok(())
    }

    fn farm(&mut self, crop: &str, rate: f64, final_output: bool) -> Result<()> {
        let per = planetary::harvest_rate(crop);
        let count = (rate / per - 1e-9).ceil().max(1.0);
        if !count.is_finite() || count > 64.0 {
            return Err(Error::Command("农业计划需要拆成不超过 64 座农业塔的批次".into()));
        }
        let planet = crate::rules::surface_ctx::canonical_planet(&self.surface);
        let field_outpost = planet == "gleba" && self.mine && matches!(crop, "yumako" | "jellynut");
        let mut remaining = count as i64;
        while remaining > 0 {
            let towers = remaining.min(12);
            let batch_rate = per * towers as f64;
            let harvest_target = if field_outpost {
                self.raw_lane(crop, batch_rate)?;
                if final_output {
                    if let Some(raw_step) = self.plan.steps.last_mut() {
                        raw_step.params.insert("_to_end".into(), json!(true));
                    }
                }
                self.plan.steps.last().map(|s| s.id.clone())
            } else {
                None
            };
            let spec = Agriculture {
                crop: crop.into(),
                towers,
                tiers: self.tier.clone(),
                compact: false,
                aquilo_heat: false,
                detached: field_outpost,
            };
            let lay = planetary::farm(&spec, &self.data)?;
            let mut step = PlanStep::new(
                &format!("s{}-farm", self.plan.steps.len() + 1),
                "sa_ag_farm",
                &format!("种植 {crop}"),
            );
            step.item = Some(crop.into());
            step.rate = batch_rate;
            step.outputs.insert(crop.into(), step.rate);
            step.power_kw = 100.0 * towers as f64;
            step.params = district::map(json!(spec));
            if let Some(raw_id) = harvest_target {
                step.params.insert("_field_outpost".into(), json!(true));
                step.params.insert("_harvest_target".into(), json!(raw_id));
            } else if final_output {
                step.params.insert("_to_end".into(), json!(true));
            }
            self.add(step, lay, &[]);
            remaining -= towers;
        }
        self.plan.warnings.push(format!("{crop} 农业塔需要匹配土壤和种子进料，果实产率按有效种植格估算"));
        Ok(())
    }

    fn reconnect_farm_seeds(&mut self) {
        let field_belt = ["express-transport-belt", "fast-transport-belt", self.tier.belt.as_str()]
            .into_iter()
            .find(|&b| self.data.belts.contains_key(b) && self.tech.entity_enabled(b, &self.data))
            .unwrap_or(self.tier.belt.as_str())
            .to_string();
        let harvest_links: Vec<_> = self.plan.steps.iter()
            .filter(|step| step.kind == "sa_ag_farm" && step.params.get("_field_outpost") == Some(&json!(true)))
            .filter_map(|farm| {
                let raw_id = farm.params.get("_harvest_target").and_then(Json::as_str)?;
                Some(belt_link_for(
                    &format!("{}-harvest", farm.id),
                    &farm.id,
                    "out",
                    raw_id,
                    "in",
                    &field_belt,
                ))
            })
            .collect();
        self.plan.steps.extend(harvest_links);

        for (crop, recipe) in [("jellynut", "jellynut-processing"), ("yumako", "yumako-processing")] {
            let farms = self.plan.steps.iter().filter(|step| {
                step.kind == "sa_ag_farm" && step.params.get("crop").and_then(Json::as_str) == Some(crop)
            });
            let processors = self.plan.steps.iter().filter(|step| {
                step.kind == "sa_biochamber" && step.params.get("recipe").and_then(Json::as_str) == Some(recipe)
                    && step.external.iter().any(|port| port["port"] == "out_seed")
            });
            let links: Vec<_> = farms.zip(processors).map(|(farm, processor)| {
                let belt = if farm.params.get("_field_outpost") == Some(&json!(true)) {
                    field_belt.as_str()
                } else {
                    self.tier.belt.as_str()
                };
                belt_link_for(&format!("{}-seed-return", farm.id), &processor.id, "out_seed",
                    &farm.id, "in_seed", belt)
            }).collect();
            self.plan.steps.extend(links);
        }

        let nut_head = self.plan.steps.iter()
            .find(|step| step.kind == "raw_lane" && step.params.get("_nutrients_head") == Some(&json!(true)))
            .map(|step| step.id.clone());
        let nut_prod = self.plan.steps.iter()
            .find(|step| {
                step.kind == "sa_biochamber"
                    && step.external.iter().any(|port| {
                        port["port"] == "out_loop"
                            && port["items"].as_array().is_some_and(|items| items.iter().any(|x| x == "nutrients"))
                    })
            })
            .map(|step| step.id.clone());
        if let (Some(head_id), Some(prod_id)) = (nut_head, nut_prod) {
            self.plan.steps.push(belt_link_for(
                &format!("{prod_id}-nutrients-loop"),
                &prod_id,
                "out_loop",
                &head_id,
                "in",
                &self.tier.belt,
            ));
        }
    }

    fn gleba_bacteria_ores(&mut self, ores: &[(String, f64)]) -> Result<()> {
        let mut bioflux_need = 0.0;
        let mut jelly_need = 0.0;
        let mut mash_need = 0.0;
        let mut nutrients_need = 0.0;
        let mut specs: Vec<(&str, i64, f64, &str, f64, &str, &str)> = Vec::new();
        for (ore, rate) in ores {
            let cultivators = (*rate / 2.4 - 1e-9).ceil().clamp(1.0, 8.0) as i64;
            let bf = 0.5 * cultivators as f64;
            let (seed_feed, seed_rate, seed_rec, cult_rec) = if ore == "iron-ore" {
                ("jelly", 1.0, "iron-bacteria", "iron-bacteria-cultivation")
            } else {
                ("yumako-mash", 0.5, "copper-bacteria", "copper-bacteria-cultivation")
            };
            bioflux_need += bf;
            if ore == "iron-ore" {
                jelly_need += seed_rate;
            } else {
                mash_need += seed_rate;
            }
            nutrients_need += (cultivators + 1) as f64 * 0.25;
            specs.push((ore.as_str(), cultivators, bf, seed_feed, seed_rate, seed_rec, cult_rec));
        }

        let avail = |map: &IndexMap<String, f64>, item: &str| map.get(item).copied().unwrap_or_default();
        let has_nutrients = avail(&self.available, "nutrients") + 1e-6 >= nutrients_need
            || self.plan.steps.iter().any(|s| s.outputs.contains_key("nutrients"));
        if !has_nutrients {
            let nut_target = nutrients_need.max(1.0);
            self.production("nutrients", nut_target, false)?;
            *self.available.entry("nutrients".into()).or_default() += nut_target;
        }
        if avail(&self.available, planetary::BIOFLUX) + 1e-6 < bioflux_need {
            let deficit = bioflux_need - avail(&self.available, planetary::BIOFLUX);
            self.production(planetary::BIOFLUX, deficit, false)?;
            *self.available.entry(planetary::BIOFLUX.into()).or_default() += deficit;
        }
        if jelly_need > 1e-6 && avail(&self.available, "jelly") + 1e-6 < jelly_need {
            let deficit = jelly_need - avail(&self.available, "jelly");
            self.production("jelly", deficit, false)?;
            *self.available.entry("jelly".into()).or_default() += deficit;
        }
        if mash_need > 1e-6 && avail(&self.available, "yumako-mash") + 1e-6 < mash_need {
            let deficit = mash_need - avail(&self.available, "yumako-mash");
            self.production("yumako-mash", deficit, false)?;
            *self.available.entry("yumako-mash".into()).or_default() += deficit;
        }

        for (ore, cultivators, bf, seed_feed, seed_rate, seed_rec, cult_rec) in specs {
            let spec = planetary::BacteriaOre {
                ore: ore.into(),
                cultivators,
                tiers: self.tier.clone(),
            };
            let lay = planetary::bacteria_ore(&spec, &self.data)?;
            let ore_rate = 2.5 * cultivators as f64;
            let nut_rate = (cultivators + 1) as f64 * 0.25;
            let mut step = PlanStep::new(
                &format!("s{}-{ore}", self.plan.steps.len() + 1),
                "sa_bacteria_ore",
                &format!("细菌培养制取 {ore} {ore_rate:.2}/s"),
            );
            step.item = Some(ore.into());
            step.rate = ore_rate;
            step.params = district::map(json!(spec));
            step.inputs.insert(planetary::BIOFLUX.into(), bf);
            step.inputs.insert(seed_feed.into(), seed_rate);
            step.inputs.insert("nutrients".into(), nut_rate);
            step.outputs.insert(ore.into(), ore_rate);
            step.power_kw = 100.0 * (cultivators + 1) as f64;
            step.needs = self
                .plan
                .steps
                .iter()
                .filter(|st| {
                    st.outputs.keys().any(|i| step.inputs.contains_key(i))
                        || (st.kind == "raw_lane"
                            && st.params.get("_nutrients_head") == Some(&json!(true)))
                })
                .map(|s| s.id.clone())
                .collect();
            self.add(step, lay, &[seed_rec.into(), cult_rec.into()]);
            for (k, v) in [
                (planetary::BIOFLUX, bf),
                (seed_feed, seed_rate),
                ("nutrients", nut_rate),
            ] {
                if let Some(spare) = self.available.get_mut(k) {
                    *spare = (*spare - v).max(0.0);
                }
            }
        }
        Ok(())
    }

    fn captive(&mut self, rate: f64, final_output: bool) -> Result<()> {
        let count = (rate * 6.0 - 1e-9).ceil().max(1.0);
        if !count.is_finite() || count > 16.0 {
            return Err(Error::Command("单组驯化虫巢最多 16 座".into()));
        }
        let flux = count * 0.02;
        let item = planetary::BIOFLUX;
        if self.available.get(item).copied().unwrap_or_default() < flux {
            let p = json!({"item":item,"rate":flux,"belt":self.tier.belt,"pole":self.tier.pole});
            let mut inlet = PlanStep::new(&format!("s{}-bioflux",self.plan.steps.len()+1),"raw_lane","接收格莱巴生物通量");
            inlet.params = district::map(p.clone());
            inlet.outputs.insert(item.into(),flux);
            self.add(inlet,production::layout("raw_lane",&p,&self.data)?,&[]);
        }
        let spec = Captive {count:count as i64,tiers:self.tier.clone(),turrets_per_spawner:2,
            egg_burner:self.data.recipes.contains_key("heating-tower")};
        let layout = planetary::captive(&spec,&self.data)?;
        let mut step = PlanStep::new(&format!("s{}-captive",self.plan.steps.len()+1),"sa_captive_spawner","驯化虫巢虫卵产线");
        step.params = district::map(json!(spec));
        step.inputs.insert(item.into(),flux);
        step.outputs.insert(planetary::EGG.into(),count/6.0);
        step.item=Some(planetary::EGG.into());
        step.rate=count/6.0;
        step.needs=self.plan.steps.iter().filter(|p|p.outputs.contains_key(item)).map(|p|p.id.clone()).collect();
        if final_output { step.params.insert("_to_end".into(),json!(true)); }
        self.add(step,layout,&[planetary::EGG.into()]);
        Ok(())
    }

    fn scrap_sources(&mut self, demands: &IndexMap<String,f64>) -> Result<()> {
        let mut raw_demand: IndexMap<String,f64> = IndexMap::new();
        let mut secondary: IndexMap<String,f64> = IndexMap::new();
        for (item,rate) in demands {
            let Some((feed, yield_)) = scrap_source(item) else { continue; };
            if feed == planetary::SCRAP {
                *raw_demand.entry(item.clone()).or_default() += rate;
            } else {
                let qty = secondary.entry(feed.into()).or_default();
                *qty = qty.max(rate/yield_);
            }
        }
        for (item,&rate) in &secondary { *raw_demand.entry(item.clone()).or_default() += rate; }
        let (_,primary) = planetary::yields(planetary::SCRAP).unwrap();
        let scrap_rate = raw_demand.iter().filter_map(|(item,rate)| {
            primary.iter().find(|(name,_)| *name==item.as_str()).map(|(_,yield_)|rate/yield_)
        }).fold(0.0,f64::max);
        if scrap_rate <= 1e-8 { return Ok(()); }
        let primary_wanted: HashSet<&str> = raw_demand.keys().map(String::as_str).collect();
        self.recycle(planetary::SCRAP, scrap_rate, Some(&primary_wanted))?;
        for (item, rate) in secondary {
            let sec_wanted: HashSet<&str> = demands
                .keys()
                .filter(|name| scrap_source(name).is_some_and(|(feed, _)| feed == item))
                .map(String::as_str)
                .collect();
            self.recycle(&item, rate, Some(&sec_wanted))?;
        }
        Ok(())
    }

    fn recycle(&mut self, item: &str, rate: f64, wanted: Option<&HashSet<&str>>) -> Result<()> {
        let (per,yields) = planetary::yields(item).ok_or_else(|| Error::Key(item.into()))?;
        let selected: Vec<(&str, f64)> = match wanted {
            Some(filter) if !filter.is_empty() => {
                let kept: Vec<_> = yields.iter().copied().filter(|(name, _)| filter.contains(name)).collect();
                if kept.is_empty() { yields.to_vec() } else { kept }
            }
            _ => yields.to_vec(),
        };
        let peak = self.data.belts[&self.tier.belt].items_per_s;
        let count_each = (peak / yields.iter().map(|(_,n)| *n).sum::<f64>().max(1.0)).min(24.0*per);
        let groups = (rate / count_each - 1e-9).ceil().max(1.0);
        if !groups.is_finite() || groups > 32.0 {
            return Err(Error::Command("回收需求超过单个计划的 32 组并行回收块".into()));
        }
        let flow = rate / groups;
        for _ in 0..groups as i64 {
            let count = (flow/per - 1e-9).ceil().max(1.0) as i64;
            let void_recyclers = if item == planetary::SCRAP {
                planetary::scrap_void_recyclers(flow)
            } else {
                count.div_euclid(3).clamp(1, 4)
            };
            let spec = ScrapSort { recyclers:count,input_item:item.into(),in_rate:Some(flow),
                outputs:selected.iter().map(|(name,_)| (*name).into()).collect(),tiers:self.tier.clone(),
                void_recyclers,modules:vec![],aquilo_heat:false,both_lanes:true };
            let lay = planetary::recycler(&spec,&self.data)?;
            let mut step = PlanStep::new(&format!("s{}-recycle",self.plan.steps.len()+1),"sa_scrap_recycler",&format!("回收并分拣 {item}"));
            step.params=district::map(json!(spec));
            if item != planetary::SCRAP { step.inputs.insert(item.into(),flow); }
            step.outputs=selected.iter().map(|(name,rate)|((*name).into(),rate*flow)).collect();
            step.power_kw=180.0*(count+spec.void_recyclers) as f64;
            step.needs=self.plan.steps.iter().filter(|s|s.outputs.contains_key(item)).map(|s|s.id.clone()).collect();
            self.add(step,lay,&[]);
        }
        Ok(())
    }

    fn finish_chemistry(&mut self, product: &str) -> Result<()> {
        let uranium_mines = self.ensure_uranium_acid_production()?;
        let networks = super::chemical_network::describe(&self.plan.steps, &self.data)?;
        if networks.is_empty() { return Ok(()); }
        let (connections, unresolved) = super::chemical_network::construction_steps(&self.plan.steps, &networks);
        let start = self.plan.steps.len();
        self.plan.steps.extend(connections.into_iter().filter(|step| step.kind == "chemical_manifold"));
        self.add_chemical_sources(&networks)?;
        let chem_deps: Vec<_> = self.plan.steps[start..].iter().map(|step| step.id.clone()).collect();
        for (fluid, net) in &networks {
            if net.sources.is_empty() || !unresolved.contains(fluid) {
                continue;
            }
            if fluid == "sulfuric-acid" && !uranium_mines.is_empty() {
                continue;
            }
            let sa_demand: f64 = self
                .plan
                .steps
                .iter()
                .filter(|s| {
                    matches!(
                        s.kind.as_str(),
                        "sa_foundry" | "sa_emp" | "sa_biochamber" | "sa_cryo" | "sa_chem_fluid"
                    )
                })
                .filter_map(|s| s.inputs.get(fluid).copied())
                .sum();
            let margin = 1e-6 * net.unassigned_rate.max(sa_demand).max(1.0);
            if net.sinks.is_empty()
                && net.external_rate == 0.0
                && sa_demand > 0.0
                && (net.unassigned_rate - sa_demand).abs() <= margin
            {
                // Handled downstream by `fluid_step::append_surface_feeds` piping from
                // the chemical cell's external outlet into the Space Age machine's inlet.
                continue;
            }
            if fluid != product || !net.sinks.is_empty() {
                return Err(Error::Command(format!("化工管网 {fluid} 缺少受支持的额外进料或余料出口（缺口 {:.3}/s，余量 {:.3}/s）",
                    net.external_rate, net.unassigned_rate)));
            }
            // Dedicated product storage follows the same settled-port path as a fluid rail receiver.
            for source in &net.sources {
                let params = json!({"item":fluid,"rate":source.rate,"belt":self.tier.belt,"pole":self.tier.pole});
                let id = format!("s{}-fluid-product", self.plan.steps.len() + 1);
                let mut tank = PlanStep::new(&id, "rail_tank", &format!("{fluid} 成品储罐"));
                tank.params = district::map(params.clone());
                self.add(tank, production::layout("rail_tank", &params, &self.data)?, &[]);
                let mut feed = fluid_step_for(&id, &["in"]);
                feed.params.insert("from".into(), json!([source]));
                feed.needs.push(source.step.clone());
                self.plan.steps.push(feed);
            }
        }
        if !uranium_mines.is_empty() {
            self.attach_uranium_acid_feeds(&uranium_mines, &networks, &chem_deps)?;
        }
        if self.plan.steps.iter().any(|s| s.params.get("recipe").is_some_and(|p| p == "coal-liquefaction")) {
            self.plan.warnings.push("煤液化启动需在重油管网投入首批重油".into());
        }
        Ok(())
    }

    fn add_chemical_sources(&mut self, networks: &std::collections::BTreeMap<String, super::chemical_network::Manifold>) -> Result<()> {
        let needs_oil_trigger = !self.instant_research && self.mine
            && self.tech.techs.get("oil-processing").is_some_and(|tech|
                !tech.researched && tech.trigger.as_deref() == Some("mine-entity"))
            && networks.get("crude-oil").is_some_and(|net| net.sources.is_empty() && net.external_rate > 0.0)
            && !self.plan.steps.iter().any(|step| step.id.ends_with("-crude-oil-buffer"));
        if needs_oil_trigger {
            // Refinery construction waits for the first extraction. Supply a
            // small tank first and let the normal fluid router reuse its well.
            let previous = self.plan.steps.len();
            self.crude_oil_source(1.0, true)?;
            let added = self.plan.steps.len() - previous;
            self.plan.steps.rotate_right(added);
        }
        for (fluid, net) in networks.iter().filter(|(_, net)| net.sources.is_empty() && net.external_rate > 0.0) {
            let local_feed = super::fluid_step::local_source(&self.surface, fluid, &self.data);
            if self.mine && local_feed {
                for sink in &net.sinks {
                    let mut step = fluid_step_for(&sink.step, &[&sink.port]);
                    step.id = format!("{}-fluid-{fluid}", sink.step);
                    step.title = format!("接入 {fluid} 原料管");
                    step.rate = sink.rate;
                    self.plan.steps.push(step);
                }
            } else if self.mine && fluid == "steam" {
                self.process_steam(net)?;
            } else {
                self.plan.warnings.push(format!("{fluid} 需要接入外部管线 {:.3}/s", net.external_rate));
            }
        }
        Ok(())
    }

    fn crude_oil_source(&mut self, rate: f64, primer: bool) -> Result<()> {
        let id = format!("s{}-crude-oil-buffer", self.plan.steps.len() + 1);
        let params = json!({"item":"crude-oil","rate":rate,"belt":self.tier.belt,"pole":self.tier.pole});
        let layout = production::layout("rail_tank", &params, &self.data)?;
        let mut tank = PlanStep::new(&id, "rail_tank", "建设原油储罐");
        tank.params = district::map(params);
        self.add(tank, layout, &[]);
        let mut source = fluid_step_for(&id, &["in"]);
        source.title = if primer { "抽取首批原油以触发炼油科技" } else { "开采原油并接入储罐" }.into();
        if primer {
            source.params.insert("_power_for_research".into(), json!(true));
        }
        source.rate = rate;
        source.outputs.insert("crude-oil".into(), rate);
        source.research = self.tech.path_for_recipes(&["pumpjack".into(), "pipe-to-ground".into()]).techs;
        self.plan.steps.push(source);
        Ok(())
    }

    fn process_steam(&mut self, steam: &super::chemical_network::Manifold) -> Result<()> {
        let power = &self.data.power;
        let boilers = (steam.external_rate / power.steam_per_boiler() - 1e-9).ceil().max(1.0) as i64;
        let mut tiers = self.tier.clone();
        tiers.inserter = "burner-inserter".into();
        let params = json!(Steam { boilers, fuel: "coal".into(), tiers });
        let layout = production::layout("steam_source", &params, &self.data)?;
        let capacity = layout.ports.iter().find(|p| p.name == "steam").unwrap().rate;
        let id = format!("s{}-steam-source", self.plan.steps.len()+1);
        let mut source = PlanStep::new(&id, "steam_source", "建设煤液化蒸汽锅炉");
        source.params = district::map(params);
        source.outputs.insert("steam".into(), capacity);
        self.add(source, layout, &[]);
        let water = format!("{id}-water");
        let mut supply = fluid_step_for(&id, &["water"]);
        supply.id = water.clone();
        self.plan.steps.push(supply);
        let fuel = format!("{id}-fuel");
        let mut coal = PlanStep::new(&fuel, "mining", "开采并输送锅炉燃煤");
        coal.needs.push(id.clone());
        coal.research = self.tech.path_for_recipes(&["electric-mining-drill".into()]).techs;
        coal.params = district::map(json!({"for":id,"ports":["fuel"],"belt":self.tier.belt,
            "pole":self.tier.pole,"drill":"electric-mining-drill"}));
        self.plan.steps.push(coal);
        for sink in &steam.sinks {
            let mut step = fluid_step_for(&sink.step, &[&sink.port]);
            step.id = format!("{}-fluid-steam", sink.step);
            step.title = "接入煤液化蒸汽".into();
            step.rate = sink.rate;
            step.needs.extend([water.clone(), fuel.clone()]);
            step.params.insert("from".into(), json!([{"step":id,"port":"steam","rate":capacity}]));
            self.plan.steps.push(step);
        }
        Ok(())
    }

    fn production_rates(
        &mut self, product: &str, rate: f64, final_output: bool,
        cargo: Option<&IndexMap<String, f64>>,
    ) -> Result<()> {
        self.production_rates_with_lanes(product, rate, final_output, cargo, &IndexMap::new())
    }

    fn production_rates_with_lanes(
        &mut self, product: &str, rate: f64, final_output: bool,
        cargo: Option<&IndexMap<String, f64>>,
        dedicated_lanes: &IndexMap<String, (f64, String)>,
    ) -> Result<()> {
        let planet = crate::rules::surface_ctx::canonical_planet(&self.surface);
        let mut req = SolveRequest::new(product, rate);
        req.assembler = Assembler::Name(self.assembler.clone());
        req.furnace = self.furnace.clone();
        req.belt = self.data.belts[&self.tier.belt].items_per_s;
        req.surface = Some(self.surface.clone());
        req.modules = self.modules.clone();
        req.beacons = i64::from(self.beacons);
        req.recipe_overrides = self.recipe_overrides.clone();
        let local_recipes: &[(&str, &str)] = match planet.as_str() {
            "vulcanus" => &[
                ("carbon", "carbon"),
                ("molten-iron", "molten-iron-from-lava"),
                ("molten-copper", "molten-copper-from-lava"),
                ("heavy-oil", "simple-coal-liquefaction"),
                ("light-oil", "heavy-oil-cracking"),
                ("petroleum-gas", "light-oil-cracking"),
                ("water", "steam-condensation"),
                ("steam", "acid-neutralisation"),
            ],
            "fulgora" => &[
                ("water", "ice-melting"),
                ("light-oil", "heavy-oil-cracking"),
            ],
            "gleba" => &[
                ("carbon", "burnt-spoilage"),
                ("spoilage", "iron-bacteria"),
            ],
            "aquilo" => &[
                ("solid-fuel", "solid-fuel-from-ammonia"),
                ("water", "ice-melting"),
            ],
            "nauvis" => &[("rocket-fuel", "rocket-fuel")],
            _ => &[],
        };
        for &(item, recipe) in local_recipes {
            if self.data.recipes.contains_key(recipe) && self.data.recipe_allowed_on(recipe, &self.surface) {
                req.recipe_overrides.entry(item.into()).or_insert_with(|| recipe.into());
            }
        }
        req.exclude_recipes = self.exclude_recipes.clone();
        if planet != "aquilo" {
            for r in [
                "solid-fuel-from-ammonia",
                "ammoniacal-solution-separation",
                "ammonia-rocket-fuel",
            ] {
                if !req.exclude_recipes.iter().any(|x| x == r) {
                    req.exclude_recipes.push(r.into());
                }
            }
        }
        // Without calcite on hand, molten metal would have to be imported from another planet.
        if matches!(planet.as_str(), "gleba" | "fulgora") && !self.available.get("calcite").is_some_and(|r| *r > 1e-6) {
            for (rname, r) in &self.data.recipes {
                if r.ingredients.iter().any(|a| {
                    matches!(a.name.as_str(), "calcite" | "molten-iron" | "molten-copper")
                }) && !req.exclude_recipes.iter().any(|x| x == rname)
                {
                    req.exclude_recipes.push(rname.clone());
                }
            }
        }
        if planet != "gleba" {
            for r in [
                "yumako-processing",
                "jellynut-processing",
                "bioflux",
                "bioplastic",
                "biosulfur",
                "biolubricant",
                "rocket-fuel-from-jelly",
                "nutrients-from-yumako-mash",
                "nutrients-from-bioflux",
                "nutrients-from-spoilage",
                "burnt-spoilage",
                "iron-bacteria",
                "copper-bacteria",
                "iron-bacteria-cultivation",
                "copper-bacteria-cultivation",
            ] {
                if !req.exclude_recipes.iter().any(|x| x == r) {
                    req.exclude_recipes.push(r.into());
                }
            }
        }
        // The first batch must be possible before research that consumes it.
        if !self.instant_research && self.data.lab_inputs.iter().any(|pack| pack == product) {
            req.exclude_recipes.extend(science_pack_cycles(&self.tech, product));
        }
        if !self.tech.recipe_enabled(nuclear::KOVAREX) {
            req.exclude_recipes.push(nuclear::KOVAREX.into());
        }
        req.module_items = self
            .data
            .modules
            .keys()
            .filter(|item| self.tech.recipe_enabled(item))
            .cloned()
            .collect();
        if !self.instant_research {
            req.unlocked_machines = Some(self.data.machines.keys().chain(self.data.sa_machines.keys())
                .filter(|machine| self.tech.entity_enabled(machine, &self.data))
                .cloned()
                .collect());
        }
        req.inputs = self
            .available
            .iter()
            .filter(|(item, rate)| {
                item.as_str() != product && **rate > 1e-6
                    && cargo.is_none_or(|cargo| !cargo.contains_key(*item))
            })
            .map(|(item, _)| item.clone())
            .collect();
        let has_coal = req.exclude_recipes.iter().any(|name| name == "basic-oil-processing");
        if has_coal {
            req.inputs.push("steam".into());
        }
        let aquilo_import_rf = planet == "aquilo"
            && product == "rocket-part"
            && !self.available.get("rocket-fuel").is_some_and(|r| *r > 1e-6);
        if aquilo_import_rf && !req.inputs.iter().any(|i| i == "rocket-fuel") {
            req.inputs.push("rocket-fuel".into());
        }
        let chemical = planet == "nauvis";
        let balance_oil = chemical || planet == "aquilo";
        let solved = loop {
            let solved = match cargo {
                Some(cargo) => solver::solve_cargo(&req, cargo, &self.data)?,
                None if balance_oil => solver::solve_closed_oil(&req, &self.data)?,
                None => solver::solve(&req, &self.data)?,
            };
            let before = req.inputs.len();
            req.inputs.retain(|item| {
                (has_coal && item == "steam")
                    || (aquilo_import_rf && item == "rocket-fuel")
                    || solved
                        .raw_inputs
                        .get(item)
                        .is_none_or(|rate| *rate <= self.available.get(item).copied().unwrap_or_default() + 1e-6)
            });
            if req.inputs.len() == before {
                break solved;
            }
        };
        for (item, amount) in &solved.raw_inputs {
            if let Some(spare) = self.available.get_mut(item) {
                *spare = (*spare - amount).max(0.0);
            }
        }
        self.plan.warnings.extend(solved.warnings.clone());
        if planet == "fulgora" {
            let demand = solved.raw_inputs.iter().filter(|(item,_)| !req.inputs.contains(item))
                .map(|(item,rate)|(item.clone(),*rate)).collect();
            self.scrap_sources(&demand)?;
        } else if planet == "gleba" {
            for (crop,rate) in solved.raw_inputs.iter().filter(|(name,_)| !req.inputs.contains(name)) {
                if matches!(crop.as_str(),"yumako"|"jellynut"|"wood") { self.farm(crop,*rate,false)?; }
            }
            let bacteria_ores: Vec<(String, f64)> = solved
                .raw_inputs
                .iter()
                .filter(|(name, rate)| {
                    matches!(name.as_str(), "iron-ore" | "copper-ore")
                        && !req.inputs.contains(*name)
                        && **rate > 1e-6
                })
                .map(|(name, rate)| (name.clone(), *rate))
                .collect();
            if self.mine && !bacteria_ores.is_empty() {
                self.gleba_bacteria_ores(&bacteria_ores)?;
            }
        }
        let local_resources = self.data.raw_resources_for_surface(&self.surface);
        let raw: HashSet<_> = solved.raw_inputs.keys().filter(|item| {
            let native_ok = if planet == "aquilo" {
                AQUILO_IMPORTED_SOLIDS.contains(&item.as_str())
            } else {
                local_resources.contains(*item)
            };
            let via_existing_bus =
                req.inputs.contains(item) && !(aquilo_import_rf && item.as_str() == "rocket-fuel");
            native_ok
                && !self.data.is_fluid(item)
                && !via_existing_bus
                && !(planet == "fulgora" && scrap_source(item).is_some())
                && !(planet == "gleba" && self.mine && matches!(item.as_str(), "iron-ore" | "copper-ore"))
        }).cloned().collect();
        let produced: HashSet<_> = solved
            .steps
            .iter()
            .flat_map(|s| s.outputs.iter().filter(|(item,rate)|
                **rate > s.inputs.get(*item).copied().unwrap_or_default()).map(|(item,_)|item))
            .cloned()
            .collect();
        let mut ready: HashSet<_> = solved
            .raw_inputs
            .keys()
            .filter(|item| !produced.contains(*item))
            .cloned()
            .collect();
        let mut prioritized_crack_fluids: HashSet<String> = HashSet::new();
        for (crack_recipe, fluid) in [
            ("heavy-oil-cracking", "heavy-oil"),
            ("light-oil-cracking", "light-oil"),
        ] {
            let has_cracker = solved.steps.iter().any(|st| st.recipe == crack_recipe);
            let has_other_consumer = solved.steps.iter().any(|st| {
                st.recipe != crack_recipe && st.inputs.get(fluid).is_some_and(|&r| r > 1e-9)
            });
            if has_cracker && has_other_consumer {
                prioritized_crack_fluids.insert(fluid.into());
            }
        }
        let mut remaining = solved.steps;
        // Nauvis assemblers make gears and cable next to their consumers instead of on the bus.
        let mut inline = if planet == "nauvis" && !self.beacons {
            let kept = |name: &str| match name.strip_prefix("lane:") {
                Some(item) => dedicated_lanes.contains_key(item),
                None => name == product || dedicated_lanes.contains_key(name)
                    || cargo.is_some_and(|cargo| cargo.contains_key(name)),
            };
            super::direct_feed::inline(&mut remaining, &kept, &self.tier, &self.data)
        } else {
            IndexMap::new()
        };
        let needs_gleba_nutrients_head = planet == "gleba"
            && self.mine
            && !self.available.get("nutrients").is_some_and(|r| *r > 1e-6)
            && !self.plan.steps.iter().any(|s| s.kind == "raw_lane" && s.params.get("_nutrients_head") == Some(&json!(true)))
            && remaining.iter().any(|s| s.machine == "biochamber")
            && remaining.iter().any(|s| s.outputs.contains_key("nutrients"));
        if needs_gleba_nutrients_head {
            let bio_machines: f64 = remaining.iter()
                .filter(|s| s.machine == "biochamber")
                .map(|s| s.machines.max(1) as f64)
                .sum();
            let loop_rate = (bio_machines * 0.35).max(1.0).min(4.0);
            self.raw_lane("nutrients", loop_rate)?;
            if let Some(head) = self.plan.steps.last_mut() {
                head.params.insert("_nutrients_head".into(), json!(true));
            }
        }
        while !remaining.is_empty() {
            let can_seed = |step: &Step, item: &str| {
                self.data.recipes[&step.recipe].catalyst_out.contains_key(item)
                    && step.outputs.get(item).copied().unwrap_or_default() > step.inputs[item]
            };
            let index = remaining
                .iter()
                .position(|s| {
                    s.inputs.keys().all(|item| {
                        (ready.contains(item)
                            && !remaining.iter().any(|other| {
                                other.recipe != s.recipe
                                    && other.outputs.get(item).copied().unwrap_or(0.0)
                                        > other.inputs.get(item).copied().unwrap_or(0.0)
                            }))
                            || can_seed(s, item)
                    })
                })
                .or_else(|| {
                    remaining
                        .iter()
                        .position(|s| s.inputs.keys().all(|item| ready.contains(item) || can_seed(s, item)))
                })
                .ok_or_else(|| Error::Command("产线配方存在循环，需要先设置外部供应".into()))?;
            let step = remaining.remove(index);
            for item in step.inputs.keys().filter(|item| !ready.contains(*item) && can_seed(&step, item)) {
                self.plan.warnings.push(format!("{} 循环需要先供应一批 {}", step.recipe, item));
            }
            ready.extend(step.outputs.keys().cloned());
            if let Some(entry) = inline.shift_remove(&step.recipe) {
                self.direct_module(step, entry, product, final_output, &raw)?;
                continue;
            }
            let split = (step.outputs.len() == 1)
                .then(|| step.outputs.iter().next())
                .flatten()
                .and_then(|(item, &total_out)| {
                    dedicated_lanes
                        .get(item)
                        .map(|(silo_rate, key)| (item.clone(), total_out, *silo_rate, key.clone()))
                });
            if let Some((out_item, total_out, silo_rate, lane_key)) = split {
                let other_rate = (total_out - silo_rate).max(0.0);
                if other_rate <= 1e-6 || total_out <= 1e-9 {
                    let before = self.plan.steps.len();
                    self.recipe_with_gates(
                        step, product, final_output, chemical, &raw,
                        &prioritized_crack_fluids, &req.recipe_overrides,
                    )?;
                    for s in &mut self.plan.steps[before..] {
                        if s.outputs.contains_key(&out_item) {
                            s.params.insert("_lane_key".into(), json!(lane_key));
                            s.params.insert("_no_meter".into(), json!(true));
                        }
                    }
                } else {
                    let scale_step = |base: &Step, frac: f64| {
                        let mut part = base.clone();
                        part.machines_exact *= frac;
                        part.machines = (part.machines_exact - 1e-9).ceil().max(1.0) as i64;
                        for v in part.inputs.values_mut() {
                            *v *= frac;
                        }
                        for v in part.outputs.values_mut() {
                            *v *= frac;
                        }
                        part
                    };
                    // Emit the dedicated local-silo slice first on its own keyed lane so
                    // upstream platform assemblers cannot drain the silo's drop belts.
                    let silo_step = scale_step(&step, (silo_rate / total_out).clamp(0.0, 1.0));
                    let other_step = scale_step(&step, (other_rate / total_out).clamp(0.0, 1.0));
                    let before = self.plan.steps.len();
                    self.recipe_with_gates(
                        silo_step, product, final_output, chemical, &raw,
                        &prioritized_crack_fluids, &req.recipe_overrides,
                    )?;
                    for s in &mut self.plan.steps[before..] {
                        if s.outputs.contains_key(&out_item) {
                            s.params.insert("_lane_key".into(), json!(lane_key));
                            s.params.insert("_no_meter".into(), json!(true));
                        }
                    }
                    self.recipe_with_gates(
                        other_step, product, final_output, chemical, &raw,
                        &prioritized_crack_fluids, &req.recipe_overrides,
                    )?;
                }
            } else {
                self.recipe_with_gates(step, product, final_output, chemical, &raw, &prioritized_crack_fluids, &req.recipe_overrides)?;
            }
        }
        Ok(())
    }

    fn local_platform_silo_inputs(
        &self,
        platform: &PlatformSupply,
        local_items: usize,
    ) -> Option<(IndexMap<String, f64>, IndexMap<String, f64>)> {
        if platform.bill.is_empty()
            || platform.rockets < 10
            || !self.tech.recipe_enabled("rocket-part")
        {
            return None;
        }
        let bus = self.bus.as_ref()?;
        let projected_end_x = bus.end_x + (local_items as i64) * 35;
        let nearest_silo_dist = bus
            .modules
            .iter()
            .chain(&bus.detached)
            .filter(|m| m.kind == "silo")
            .flat_map(|m| m.entities.iter())
            .filter(|e| e.name == "rocket-silo")
            .map(|e| (projected_end_x - e.x).abs())
            .min()?;
        const MAX_EXISTING_SILO_DIST: i64 = 800;
        if nearest_silo_dist <= MAX_EXISTING_SILO_DIST {
            return None;
        }
        let recipe = self.data.recipes.get("rocket-part")?;
        if recipe.ingredients.is_empty()
            || recipe.ingredients.len() > 3
            || recipe.ingredients.iter().any(|a| a.kind != "item")
        {
            return None;
        }
        let planet = crate::rules::surface_ctx::canonical_planet(&self.surface);
        let mut rates = IndexMap::new();
        let mut extra_bus_rates = IndexMap::new();
        let mut min_rate = f64::INFINITY;
        const LOCAL_SILO_MIN_SPARE: f64 = 0.25;
        for ing in &recipe.ingredients {
            let mut lane_supply: f64 = bus
                .lanes
                .iter()
                .filter(|l| !l.has_key() && l.item == ing.name && l.supply > 1e-6)
                .map(|l| l.supply)
                .sum();
            if lane_supply <= 1e-6 {
                return None;
            }
            let reachable_spare: f64 = bus
                .lanes
                .iter()
                .filter(|l| {
                    !l.has_key()
                        && l.item == ing.name
                        && (!bus.trimmed(l) || bus.end_x - bus.key_end(l) <= MAX_EXISTING_SILO_DIST)
                })
                .map(|l| (l.supply - l.demand).max(0.0))
                .sum();
            // When placing a local rocket silo far downstream of older Nauvis silos, legacy lanes
            // for rocket-part ingredients are often fully subscribed or trimmed behind upstream
            // plumbing. Top up any undersupplied ingredient locally so the new silo taps fresh,
            // adjacent lanes instead of starving on a shared side lane.
            if planet == "nauvis"
                && reachable_spare < LOCAL_SILO_MIN_SPARE
                && self.tech.recipe_enabled(&ing.name)
            {
                extra_bus_rates.insert(ing.name.clone(), LOCAL_SILO_MIN_SPARE);
                lane_supply += LOCAL_SILO_MIN_SPARE;
            }
            min_rate = min_rate.min(lane_supply / ing.amount.max(1e-6));
            rates.insert(ing.name.clone(), ing.amount);
        }
        if !min_rate.is_finite() || min_rate <= 1e-6 {
            return None;
        }
        let per_silo = min_rate.clamp(0.1, 0.25);
        for amount in rates.values_mut() {
            *amount *= per_silo;
        }
        Some((rates, extra_bus_rates))
    }

    fn append_local_platform_silos(
        &mut self,
        depot_id: &str,
        rates: IndexMap<String, f64>,
        silo_tap_keys: &IndexMap<String, String>,
    ) -> Result<()> {
        let mut items: Vec<_> = rates.keys().cloned().collect();
        items.sort();
        let recipe = "rocket-part";
        let per_silo = rates.values().copied().fold(f64::INFINITY, f64::min).max(0.1);
        let is_aquilo = crate::rules::surface_ctx::canonical_planet(&self.surface) == "aquilo";
        let with_roboport = !is_aquilo && self.tech.entity_enabled("roboport", &self.data);
        let spec = production::Silo {
            items,
            rates: rates.clone(),
            recipe: recipe.into(),
            auto_launch: false,
            roboport: with_roboport,
            modules: vec![],
            tiers: self.tier.clone(),
        };
        let mut params = json!(spec);
        if is_aquilo {
            params["aquilo_heat"] = json!(true);
        }
        params["_share_inputs"] = json!(true);
        let active_tap_keys: IndexMap<String, String> = silo_tap_keys
            .iter()
            .filter(|(_, key)| {
                self.plan
                    .steps
                    .iter()
                    .any(|s| s.params.get("_lane_key").and_then(Json::as_str) == Some(key.as_str()))
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !active_tap_keys.is_empty() {
            params["_tap_keys"] = json!(active_tap_keys);
            params["_protect_quota_inputs"] = json!(true);
        }
        let lay = production::layout("silo", &params, &self.data)?;
        let mut step = PlanStep::new(
            &format!("s{}-silo", self.plan.steps.len() + 1),
            "silo",
            &format!("本地火箭发射井（rocket-part {per_silo:.3}/s）"),
        );
        step.params = super::district::map(params);
        step.rate = per_silo;
        step.inputs = rates;
        step.power_kw = 3990.0;
        let mut needs = vec![depot_id.to_string()];
        for s in &self.plan.steps {
            let keyed = s
                .params
                .get("_lane_key")
                .and_then(Json::as_str)
                .is_some_and(|k| active_tap_keys.values().any(|v| v == k));
            if (keyed || s.outputs.contains_key("rocket-fuel")) && !needs.contains(&s.id) {
                needs.push(s.id.clone());
            }
        }
        step.needs = needs;
        self.add(step, lay, &[recipe.to_string()]);
        Ok(())
    }

    fn platform_depot(&mut self, platform: &PlatformSupply, reserve_landing: bool) -> Result<Vec<String>> {
        if reserve_landing && platform.exports.len() != 1 {
            return Err(Error::Command("一颗星只能建一座货运着陆台，此模板需要多货物卸载支持".into()));
        }
        let planet = crate::rules::surface_ctx::canonical_planet(&self.surface);
        let imported: Vec<String> = platform
            .depot
            .items
            .iter()
            .filter(|item| is_off_planet_platform_item(item, &self.surface, &self.data))
            .cloned()
            .collect();
        let mut local_depot = platform.depot.clone();
        if !imported.is_empty() {
            let imported_set: HashSet<&str> = imported.iter().map(String::as_str).collect();
            local_depot.items.retain(|it| !imported_set.contains(it.as_str()));
            local_depot.rates.retain(|it, _| !imported_set.contains(it.as_str()));
            local_depot.bars.retain(|it, _| !imported_set.contains(it.as_str()));
            local_depot.limits.retain(|it, _| !imported_set.contains(it.as_str()));
            self.plan.warnings.push(format!(
                "以下平台部件为外星专属成品，不在 {planet} 建造产线，将由货运着陆台物流网直接供货发射井：{}",
                imported.join("、")
            ));
            if !self.has_landing_pad {
                self.plan.warnings.push(format!(
                    "{planet} 尚未检测到货运着陆台，请在发射前将上述外星部件运抵发射井物流网"
                ));
            }
        }
        if planet == "nauvis"
            && local_depot.items.iter().any(|it| it == "rocket-turret")
            && self.available.get("carbon-fiber").copied().unwrap_or(0.0) <= 1e-6
        {
            return Err(Error::Command(
                "rocket-turret 需要外星原料 carbon-fiber，但当前总线没有 carbon-fiber 车道；请先在 Gleba 生产 carbon-fiber 并通过 space_ops(action='setup_route') 运回 Nauvis 着陆台".into(),
            ));
        }
        // Clamp any quota-limited platform depot item whose requested horizon_s fill rate would
        // exceed one dedicated single-lane producer module (40 dual-row assemblers or 1 input belt).
        let belt_speed = self.data.belts.get(&self.tier.belt).map_or(15.0, |b| b.items_per_s);
        let near_ips = self.data.inserter_of(&self.tier.inserter).map_or(2.31, |i| i.items_per_s(1));
        let far_ips = self.data.inserters.get("long-handed-inserter").map_or(1.15, |i| i.items_per_s(1));
        let asm_speed = self.data.machines.get(&self.assembler).map_or(1.0, |m| m.speed);
        let dual_arms = self.tech.entity_enabled("long-handed-inserter", &self.data);
        for (item, rate) in &mut local_depot.rates {
            let Some(rec) = self.data.recipes.get(item) else { continue };
            if rec.ingredients.iter().chain(&rec.products).any(|a| a.kind == "fluid") || rec.time <= 0.0 {
                continue;
            }
            let Some(prod) = rec.products.iter().find(|p| p.kind == "item" && p.name == *item && p.amount > 0.0) else {
                continue;
            };
            let max_ing = rec.ingredients.iter().filter(|a| a.kind == "item").map(|a| a.amount).fold(0.0_f64, f64::max);
            if max_ing <= 0.0 {
                continue;
            }
            let belt_cap = (belt_speed / max_ing) * prod.amount * 0.95;
            let per_m = asm_speed / rec.time;
            let load_x: f64 = rec.ingredients.iter().take(2).map(|a| a.amount * per_m).sum();
            let load_y: f64 = rec.ingredients.iter().skip(2).take(2).map(|a| a.amount * per_m).sum();
            let load_z: f64 = rec.ingredients.iter().skip(4).map(|a| a.amount * per_m).sum();
            let load_out = prod.amount * per_m;
            let util = |cap: f64, load: f64| if load > 0.0 { cap / load } else { 1.0 };
            let ratio = |a: f64, b: f64| {
                1.0_f64.min(util(near_ips, a)).min(util(far_ips, b)).min(util(far_ips, load_z)).min(util(near_ips, load_out))
            };
            let dual = load_z == 0.0 && (load_y > 0.0 || dual_arms);
            let max_exact = if dual {
                20.0 * (ratio(load_x, load_y) + ratio(load_y, load_x))
            } else {
                18.0 * ratio(load_x, load_y)
            };
            let machine_cap = max_exact * prod.amount * per_m * 0.95;
            let cap = belt_cap.min(machine_cap);
            if cap > 1e-4 && *rate > cap {
                self.plan.warnings.push(format!(
                    "{item} 补给速率由 {:.3}/s 下调至单模块上限 {:.3}/s 以保留单条专用补给车道",
                    *rate, cap
                ));
                *rate = cap;
            }
        }
        let local_silo = self.local_platform_silo_inputs(platform, local_depot.items.len());
        let extra_bus_rates = local_silo
            .as_ref()
            .map(|(_, extra)| extra.clone())
            .unwrap_or_default();
        if !local_depot.items.is_empty() {
            let recurring_stores: HashSet<String> = platform.hub_stores.keys().cloned().collect();
            let silo_tap_keys = self.dedicated_depot(
                local_depot,
                &extra_bus_rates,
                &recurring_stores,
                "platform",
                "太空平台补给站",
            )?;
            if let Some((rates, _)) = local_silo {
                if let Some(depot_id) = self
                    .plan
                    .steps
                    .iter()
                    .rev()
                    .find(|s| s.kind == "depot")
                    .map(|s| s.id.clone())
                {
                    self.append_local_platform_silos(&depot_id, rates, &silo_tap_keys)?;
                }
            }
        }
        if reserve_landing {
            let (item, rate) = platform.exports.first().expect("single checked export");
            let mut spec = LandingSpec::new(item, *rate);
            spec.belt = self.tier.belt.clone();
            spec.inserter = self.tier.inserter.clone();
            spec.pole = self.tier.pole.clone();
            let mut step = PlanStep::new(&format!("s{}-landing", self.plan.steps.len() + 1), "landing", "货运着陆台");
            step.params = district::map(json!(spec));
            step.item = Some(item.clone());
            step.rate = *rate;
            step.outputs.insert(item.clone(), *rate);
            self.add(step, build_landing(&spec, &self.data)?, &[]);
        }
        self.plan.warnings.push(format!("预计需要 {} 枚火箭；建完补给站后再执行 launch_platform", platform.rockets));
        if platform.draw_kw > platform.generation_kw {
            self.plan.warnings.push(format!("平台满载需 {:.0} kW，轨道发电约 {:.0} kW",
                platform.draw_kw, platform.generation_kw));
        }
        if !self.meters {
            self.plan.warnings.push("未研究电路网络，上游未安装定额放行；补给站仍按清单限量".into());
        }
        Ok(imported)
    }

    fn mall_depot(&mut self, depot: DepotSpec) -> Result<()> {
        self.plan.rate = depot.rates.values().sum();
        self.dedicated_depot(depot, &IndexMap::new(), &HashSet::new(), "mall", "总线建材街成品库")?;
        Ok(())
    }

    fn dedicated_depot(
        &mut self,
        mut depot: DepotSpec,
        extra_bus_rates: &IndexMap<String, f64>,
        recurring_stores: &HashSet<String>,
        usage: &str,
        title: &str,
    ) -> Result<IndexMap<String, String>> {
        depot.belt = self.tier.belt.clone();
        depot.inserter = self.tier.inserter.clone();
        depot.pole = self.tier.pole.clone();
        // A depot has one physical intake per item: reject impossible rates
        // before expanding a huge number of production modules.
        let intake = self.data.belts[&depot.belt].items_per_s
            .min(self.data.inserter_of(&depot.inserter)
                .ok_or_else(|| Error::Command("补给站机械臂不可用".into()))?.items_per_s(1));
        if depot.rates.values().any(|rate| *rate > intake + 1e-9) {
            return Err(Error::Command(format!("补给站单种货物入站速率不能超过 {intake:.3}/s")));
        }
        let mut cargo_rates = depot.rates.clone();
        let mut dedicated_lanes = IndexMap::new();
        let mut silo_tap_keys = IndexMap::new();
        for (item, rate) in extra_bus_rates {
            if !cargo_rates.contains_key(item) && *rate > 0.0 {
                let key = format!("{}:silo:{item}", self.plan.id);
                cargo_rates.insert(item.clone(), *rate);
                dedicated_lanes.insert(item.clone(), (*rate, key.clone()));
                silo_tap_keys.insert(item.clone(), key);
            }
        }
        self.production_rates_with_lanes(
            &format!("{usage}-cargo"),
            1.0,
            false,
            Some(&cargo_rates),
            &dedicated_lanes,
        )?;

        let mut keys = IndexMap::new();
        for (item, rate) in &depot.rates {
            let mut supply = 0.0;
            let mut sources = Vec::new();
            for (i, step) in self.plan.steps.iter().enumerate().filter(|(_, s)| s.outputs.contains_key(item)) {
                let lay = production::layout(&step.kind, &json!(step.params), &self.data)?;
                let mut ports = lay.ports.iter().filter(|p| p.kind == "out" && !p.external && p.items.len() == 1);
                if let Some(port) = ports.find(|p| p.items[0] == *item) {
                    if !port.rate.is_finite() {
                        return Err(Error::Command(format!("{item} 的总线出口速率无效")));
                    }
                    supply += step.outputs[item];
                    sources.push(i);
                }
            }
            if sources.len() != 1 || supply < rate * (1.0 - 1e-5) {
                return Err(Error::Command(format!("{item} 暂不能以单条专用车道可靠送入补给站")));
            }
            let key = format!("{}:{usage}:{item}", self.plan.id);
            keys.insert(item.clone(), key.clone());
            let i = sources[0];
            if self.plan.steps[i].params.contains_key("_lane_key") {
                return Err(Error::Command(format!("{item} 与另一种货物共用多产物出口")));
            }
            let shared_input = self.plan.steps.iter().any(|s| s.inputs.contains_key(item));
            let producer = &mut self.plan.steps[i];
            producer.params.insert("_lane_key".into(), json!(key));
            let limit = if item == ROBOT && depot.robots > 0 {
                Some(depot.robots)
            } else {
                depot.limits.get(item).copied()
            };
            // Recurring ship consumables (ammo, fuel, repair packs) are bounded by the depot
            // chest bar instead of a one-shot lifetime quota so the depot automatically refills
            // after every interplanetary voyage.
            let recurring = recurring_stores.contains(item);
            if let Some(count) = limit.filter(|_| self.meters && !shared_input && !recurring) {
                producer.params.insert("_quota".into(), json!(count));
            } else {
                producer.params.insert("_no_meter".into(), json!(true));
            }
        }
        for step in &mut self.plan.steps {
            let taps: IndexMap<_, _> = step.inputs.keys().filter_map(|i| keys.get(i).map(|key| (i, key))).collect();
            if !taps.is_empty() {
                step.params.insert("_tap_keys".into(), json!(taps));
            }
            if !step.inputs.is_empty() {
                step.params.insert("_share_inputs".into(), json!(true));
            }
            if !step.outputs.is_empty() {
                step.params.insert("_protect_quota_inputs".into(), json!(true));
            }
        }

        let uranium_mines = self.ensure_uranium_acid_production()?;
        let networks = super::chemical_network::describe(&self.plan.steps, &self.data)?;
        let (connections, mut unresolved) = super::chemical_network::construction_steps(&self.plan.steps, &networks);
        if !uranium_mines.is_empty() {
            unresolved.retain(|f| f != "sulfuric-acid");
        }
        let chemical_dependencies: Vec<_> = connections.iter().map(|c| c.id.clone()).collect();
        self.plan.steps.extend(connections);
        if !uranium_mines.is_empty() {
            self.attach_uranium_acid_feeds(&uranium_mines, &networks, &chemical_dependencies)?;
        }
        if !unresolved.is_empty() {
            self.plan.warnings.push(format!("下列化工流体未获得完整隔离管网：{}", unresolved.join("、")));
        }
        let depot_id = format!("s{}-depot", self.plan.steps.len() + 1);
        let mut step = PlanStep::new(&depot_id, "depot", title);
        step.params = district::map(json!(depot));
        step.params.insert("_tap_keys".into(), json!(keys));
        step.params.insert("_protect_quota_inputs".into(), json!(true));
        if !networks.is_empty() {
            step.params.insert("_chemical_networks".into(), json!(networks));
        }
        step.inputs = depot.rates.clone();
        step.needs = self.plan.steps.iter().filter(|s| s.outputs.keys().any(|i| keys.contains_key(i)))
            .map(|s| s.id.clone()).chain(chemical_dependencies).collect();
        step.rate = step.inputs.values().sum();
        self.add(step, build_depot(&depot, &self.data)?, &[]);

        Ok(silo_tap_keys)
    }

    fn rocket_silos(&mut self, s: Step, target: &str, raw: &HashSet<String>) -> Result<()> {
        let recipe_time = {
            let recipe = &self.data.recipes[&s.recipe];
            if !s.outputs.contains_key(target) || s.outputs.len() != 1 {
                return Err(Error::Command(format!("{} 在发射井内生产，不能作为总线原料", s.recipe)));
            }
            if s.inputs.is_empty() || s.inputs.len() > 3 || recipe.ingredients.iter().any(|a| a.kind != "item") {
                return Err(Error::Command(format!("{} 的发射井模板只接 1 至 3 种固体原料", s.recipe)));
            }
            recipe.time
        };
        if self.mine {
            for (ingredient, &ing_rate) in s.inputs.iter().filter(|(item, _)| raw.contains(*item)) {
                self.ensure_raw_lane(ingredient, ing_rate)?;
            }
        }

        // The solver may have assumed beacons. Our compact silo has none, so
        // calculate the actual throughput using only the fitted silo modules.
        let effect = self.data.effect(&s.modules, Some(&s.machine), Some(&s.recipe), &[], None, 0)?;
        let cap = self.data.machines[&s.machine].speed * effect.speed_mult() / recipe_time;
        let arm = self.data.inserter_of(&self.tier.inserter)
            .ok_or_else(|| Error::Command(format!("无效的机械臂 {}", self.tier.inserter)))?.items_per_s(1);
        let belt = self.data.belts[&self.tier.belt].items_per_s;
        let each = arm.min(belt);
        let raw_count = (s.crafts_per_s / cap).max(
            s.inputs.values().map(|rate| rate / each).fold(0.0, f64::max),
        );
        if !raw_count.is_finite() || raw_count >= i64::MAX as f64 {
            return Err(Error::Command("火箭发射井无法达到目标产率".into()));
        }
        let count = (raw_count - 1e-9).ceil().max(1.0) as i64;
        let rate = s.outputs[target] / count as f64;
        let rates: IndexMap<String, f64> = s.inputs.iter()
            .map(|(item, r)| (item.clone(), r / count as f64)).collect();
        let mut items: Vec<_> = rates.keys().cloned().collect();
        items.sort();
        self.plan.warnings.push("火箭零件留在发射井内，不上总线；太空时代需有目标平台才发射".into());

        let mut required = s.modules.clone();
        required.push(s.recipe.clone());
        for _ in 0..count {
            let spec = production::Silo {
                items: items.clone(),
                rates: rates.clone(),
                recipe: s.recipe.clone(),
                auto_launch: false,
                roboport: false,
                modules: s.modules.clone(),
                tiers: self.tier.clone(),
            };
            let mut params = json!(spec);
            if crate::rules::surface_ctx::canonical_planet(&self.surface) == "aquilo" {
                params["aquilo_heat"] = json!(true);
            }
            let lay = production::layout("silo", &params, &self.data)?;
            let mut step = PlanStep::new(
                &format!("s{}-silo", self.plan.steps.len() + 1),
                "silo", &format!("火箭发射井（{target} {rate:.3}/s）"),
            );
            step.params = super::district::map(params);
            step.rate = rate;
            step.inputs = rates.clone();
            // Space Age 2.1's active power is higher than the idle prototype.
            step.power_kw = 3990.0 * effect.power_mult();
            step.needs = self.plan.steps.iter()
                .filter(|prior| prior.outputs.keys().any(|item| rates.contains_key(item)))
                .map(|prior| prior.id.clone()).collect();
            let installed: IndexMap<String, i64> = s.modules.iter().fold(IndexMap::new(), |mut counts, item| {
                *counts.entry(item.clone()).or_default() += 1;
                counts
            });
            let added = self.plan.steps.len();
            self.add(step, lay, &required);
            for (item, n) in installed {
                *self.plan.steps[added].bom.entry(item.clone()).or_default() += n;
                *self.plan.bom.entry(item).or_default() += n;
            }
        }
        Ok(())
    }

    fn append_vulcanus_stone_buffer(&mut self, product: &str) -> Result<()> {
        if crate::rules::surface_ctx::canonical_planet(&self.surface) != "vulcanus"
            || product == "stone"
        {
            return Ok(());
        }
        let stone_out: f64 = self
            .plan
            .steps
            .iter()
            .filter_map(|s| s.outputs.get("stone").copied())
            .sum();
        let stone_in: f64 = self
            .plan
            .steps
            .iter()
            .filter_map(|s| s.inputs.get("stone").copied())
            .sum();
        let surplus = stone_out - stone_in;
        if surplus <= 1e-6 {
            return Ok(());
        }
        let belt_cap = self
            .data
            .belts
            .get(&self.tier.belt)
            .map(|b| b.items_per_s)
            .unwrap_or(15.0);
        let rate = surplus.min(belt_cap);
        let chest = if self.data.sizes.contains_key("steel-chest")
            && self.tech.entity_enabled("steel-chest", &self.data)
        {
            "steel-chest"
        } else {
            "iron-chest"
        };
        let params = json!({
            "item": "stone",
            "rate": rate,
            "belt": self.tier.belt,
            "pole": self.tier.pole,
            "inserter": self.tier.inserter,
            "chest": chest,
            "chests": 8,
        });
        let id = format!("s{}-stone-buffer", self.plan.steps.len() + 1);
        let mut step = PlanStep::new(&id, "byproduct_buffer", "缓存熔岩冶炼副产石头防堵");
        step.params = district::map(params.clone());
        step.params.insert("_no_meter".into(), json!(true));
        step.params.insert("_share_inputs".into(), json!(true));
        // Every Vulcanus stone surplus line gets a last way out to lava, built once the
        // buffer module is placed. Normal stone consumers were already subtracted above.
        step.params.insert("_overflow_lava".into(), json!(true));
        step.inputs.insert("stone".into(), rate);
        step.rate = rate;
        step.needs = self
            .plan
            .steps
            .iter()
            .filter(|s| s.outputs.contains_key("stone"))
            .map(|s| s.id.clone())
            .collect();
        let insert_pos = self
            .plan
            .steps
            .iter()
            .rposition(|s| s.outputs.contains_key("stone") || s.inputs.contains_key("stone"))
            .map(|idx| idx + 1);
        let lay = production::layout("byproduct_buffer", &params, &self.data)?;
        self.add(step, lay, &[]);
        if let Some(pos) = insert_pos {
            if pos < self.plan.steps.len().saturating_sub(1) {
                let buf_step = self.plan.steps.pop().unwrap();
                self.plan.steps.insert(pos, buf_step);
            }
        }
        Ok(())
    }

    fn raw_lane(&mut self, item: &str, rate: f64) -> Result<()> {
        let planet = crate::rules::surface_ctx::canonical_planet(&self.surface);
        let is_aquilo = planet == "aquilo";
        let vulcanus_rock_tungsten = planet == "vulcanus"
            && item == "tungsten-ore"
            && !self.instant_research
            && !self.tech.entity_enabled("big-mining-drill", &self.data);
        let params = json!({"item":item,"rate":rate,"belt":self.tier.belt,"pole":self.tier.pole,"aquilo_heat":is_aquilo});
        let raw_id = format!("s{}-raw", self.plan.steps.len() + 1);
        let mut step = PlanStep::new(&raw_id, "raw_lane", "固体原料入口");
        step.params = district::map(params.clone());
        if vulcanus_rock_tungsten {
            step.params.insert("_rock_harvest".into(), json!(true));
        }
        step.outputs.insert(item.into(), rate);
        self.add(step, production::layout("raw_lane", &params, &self.data)?, &[]);
        if vulcanus_rock_tungsten {
            let unload_id = format!("{raw_id}-rock-unload");
            let mut unload = PlanStep::new(
                &unload_id,
                "rock_unloader",
                "调度建筑机器人采集火山岩并卸出钨矿",
            );
            unload.item = Some(item.into());
            unload.rate = rate;
            unload.params = district::map(json!({
                "item": item,
                "rate": rate,
                "belt": self.tier.belt,
                "inserter": self.tier.inserter,
                "pole": self.tier.pole,
                "max_rocks": 45,
            }));
            unload.research = self.tech.path_for_recipes(&[
                self.tier.inserter.clone(),
                self.tier.belt.clone(),
                self.tier.pole.clone(),
            ]).techs;
            self.plan.steps.push(unload);
            let link = belt_link_for(
                &format!("{raw_id}-rock-link"),
                &unload_id,
                "out",
                &raw_id,
                "in",
                &self.tier.belt,
            );
            self.plan.steps.push(link);
        }
        if is_aquilo && self.has_landing_pad && AQUILO_IMPORTED_SOLIDS.contains(&item) {
            let unload_id = format!("{raw_id}-pad-unload");
            let mut unload = PlanStep::new(
                &unload_id,
                "pad_unloader",
                &format!("从阿奎罗着陆台卸出 {item}"),
            );
            unload.item = Some(item.into());
            unload.rate = rate;
            unload.params = district::map(json!({
                "item": item,
                "rate": rate,
                "belt": self.tier.belt,
                "inserter": self.tier.inserter,
                "pole": self.tier.pole,
                "aquilo_heat": true,
            }));
            unload.research = self.tech.path_for_recipes(&[
                self.tier.inserter.clone(),
                self.tier.belt.clone(),
                self.tier.pole.clone(),
            ]).techs;
            self.plan.steps.push(unload);
            let link = belt_link_for(
                &format!("{raw_id}-pad-link"),
                &unload_id,
                "out",
                &raw_id,
                "in",
                &self.tier.belt,
            );
            self.plan.steps.push(link);
        }
        Ok(())
    }

    fn ensure_raw_lane(&mut self, item: &str, rate: f64) -> Result<()> {
        let claimed: f64 = self
            .plan
            .steps
            .iter()
            .filter(|step| step.kind == "raw_lane")
            .map(|step| step.outputs.get(item).copied().unwrap_or_default())
            .sum();
        let demand: f64 = self
            .plan
            .steps
            .iter()
            .filter(|step| !matches!(step.kind.as_str(), "raw_lane" | "pad_unloader" | "rock_unloader" | "belt_link"))
            .map(|step| step.inputs.get(item).copied().unwrap_or_default())
            .sum::<f64>()
            + rate;
        let need = demand - claimed;
        if need > 1e-6 {
            let belt_cap = self
                .data
                .belts
                .get(&self.tier.belt)
                .map(|b| b.items_per_s)
                .unwrap_or(15.0);
            if let Some(existing) = self.plan.steps.iter_mut().find(|step| {
                step.kind == "raw_lane"
                    && step.params.get("item").and_then(Json::as_str) == Some(item)
                    && step.params.get("_nutrients_head") != Some(&json!(true))
                    && step.params.get("_rock_harvest") != Some(&json!(true))
                    && step.outputs.get(item).copied().unwrap_or_default() + need <= belt_cap - 1e-6
            }) {
                let next = existing.outputs.get(item).copied().unwrap_or_default() + need;
                existing.outputs.insert(item.into(), next);
                existing.params.insert("rate".into(), json!(next));
                for ext in &mut existing.external {
                    ext["rate"] = json!(next);
                }
                return Ok(());
            }
            self.raw_lane(item, need)?;
        }
        Ok(())
    }

    fn cracking_fluid_gate(&mut self, recipe: &str, prioritized_crack_fluids: &HashSet<String>) -> Option<FluidGate> {
        let fluid = match recipe {
            "heavy-oil-cracking" => "heavy-oil",
            "light-oil-cracking" => "light-oil",
            _ => return None,
        };
        if !prioritized_crack_fluids.contains(fluid) {
            return None;
        }
        let circuit_ready = self.meters || self.tech.researched("circuit-network") || self.instant_research;
        let hardware_ready = (self.tech.entity_enabled(TANK, &self.data)
            || !self.tech.path_for_recipes(&[TANK.into()]).techs.is_empty())
            && (self.tech.entity_enabled(PUMP, &self.data)
                || !self.tech.path_for_recipes(&[PUMP.into()]).techs.is_empty());
        if !circuit_ready || !hardware_ready {
            self.plan.warnings.push(format!(
                "未解锁电路网络或流体储罐/泵，{recipe} 未安装储罐电路优先闸门，裂解可能抢占 {fluid}"
            ));
            return None;
        }
        let threshold = if crate::rules::surface_ctx::canonical_planet(&self.surface) == "vulcanus" {
            200
        } else {
            DEFAULT_CRACK_GATE_THRESHOLD
        };
        Some(FluidGate {
            fluid: fluid.into(),
            threshold,
        })
    }

    fn chemical_cells(&mut self, s: Step, raw: &HashSet<String>, prioritized_crack_fluids: &HashSet<String>) -> Result<()> {
        for (item, rate) in s.inputs.iter().filter(|(item, _)| raw.contains(*item)) {
            self.ensure_raw_lane(item, *rate)?;
        }
        let recipe = &self.data.recipes[&s.recipe];
        let machine_power_w = self.data.machine_of(&s.machine).ok_or_else(|| Error::Key(s.machine.clone()))?.power_w.unwrap_or_default();
        let belt = self.data.belts[&self.tier.belt].items_per_s;
        let arm = self.data.inserter_of(&self.tier.inserter)
            .ok_or_else(|| Error::Command("化工模板机械臂不可用".into()))?.items_per_s(1);
        let transfer = belt.min(arm);
        let solid_load = [
            (&recipe.ingredients, &s.inputs),
            (&recipe.products, &s.outputs),
        ].into_iter().flat_map(|(amounts, rates)| {
            amounts.iter().filter(|a| a.kind == "item").filter_map(|a| rates.get(&a.name).copied())
        }).fold(0.0, f64::max);
        let total = (s.machines_exact.max(solid_load / transfer) - 1e-9).ceil().max(1.0);
        if !total.is_finite() || total > 128.0 {
            return Err(Error::Command(format!("{} 超出紧凑化工模板的生产规模", s.recipe)));
        }
        let n = total as i64;
        let fluid_gate = self.cracking_fluid_gate(&s.recipe, prioritized_crack_fluids);
        let power_kw = machine_power_w / 1000.0
            * self.data.effect(&s.modules, Some(&s.machine), Some(&s.recipe), &s.beacon_modules, None, s.beacons as usize)?.power_mult()
            + 480.0 * s.beacons as f64
            + if fluid_gate.is_some() { PUMP_KW } else { 0.0 };
        let per_machine = |rates: &IndexMap<String, f64>| {
            rates.iter().map(|(name, rate)| (name.clone(), rate / total)).collect::<IndexMap<_, _>>()
        };
        for _ in 0..n {
            let spec = ChemicalCell {
                recipe: s.recipe.clone(), machine: s.machine.clone(),
                inputs: per_machine(&s.inputs), outputs: per_machine(&s.outputs),
                belt: self.tier.belt.clone(), inserter: self.tier.inserter.clone(),
                pole: self.tier.pole.clone(), modules: s.modules.clone(),
            };
            let mut params = json!(spec);
            if crate::rules::surface_ctx::canonical_planet(&self.surface) == "aquilo" {
                params["aquilo_heat"] = json!(true);
            }
            if !s.beacon_modules.is_empty() {
                params["beacon_modules"] = json!(s.beacon_modules);
            }
            if let Some(gate) = &fluid_gate {
                params["fluid_gate"] = json!(gate);
            }
            let lay = production::layout("chemical_cell", &params, &self.data)?;
            let mut step = PlanStep::new(
                &format!("s{}-chemical", self.plan.steps.len() + 1),
                "chemical_cell", &format!("{} 化工单元", s.recipe),
            );
            step.params = district::map(params);
            step.inputs = spec.inputs;
            step.outputs = spec.outputs;
            let item = s.outputs.keys().next().cloned();
            step.rate = item.as_ref().map_or(0.0, |item| step.outputs[item]);
            step.item = item;
            step.power_kw = power_kw;
            let parents = self.plan.steps.iter().filter(|p| p.outputs.keys().any(|item| step.inputs.contains_key(item)));
            step.needs = parents.map(|s| s.id.clone()).collect();
            let mut requirements = s.modules.clone();
            requirements.extend(s.beacon_modules.iter().cloned());
            requirements.push(s.recipe.clone());
            let idx = self.plan.steps.len();
            self.add(step, lay, &requirements);
            for module in s.modules.iter().chain(&s.beacon_modules) {
                *self.plan.steps[idx].bom.entry(module.clone()).or_default() += 1;
                *self.plan.bom.entry(module.clone()).or_default() += 1;
            }
        }
        Ok(())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn recipe(&mut self, s: Step, target: &str, final_output: bool, chemical: bool, raw: &HashSet<String>) -> Result<()> {
        let overrides = self.recipe_overrides.clone();
        self.recipe_with_gates(s, target, final_output, chemical, raw, &HashSet::new(), &overrides)
    }

    fn recipe_with_gates(
        &mut self,
        s: Step,
        target: &str,
        final_output: bool,
        chemical: bool,
        raw: &HashSet<String>,
        prioritized_crack_fluids: &HashSet<String>,
        recipe_overrides: &IndexMap<String, String>,
    ) -> Result<()> {
        if s.recipe == nuclear::PROCESSING {
            return self.uranium_processing(s, target);
        }
        if s.recipe == nuclear::KOVAREX {
            return self.enrichment(s, target, final_output);
        }
        let recipe = &self.data.recipes[&s.recipe];
        let has_fluid = recipe.ingredients.iter().chain(&recipe.products).any(|a| a.kind == "fluid");
        let assembler_with_ports = matches!(s.machine.as_str(), "assembling-machine-2" | "assembling-machine-3");
        let chemical_plant_with_solid_output = s.machine == "chemical-plant"
            && recipe.products.iter().any(|amount| amount.kind == "item");
        let planet = crate::rules::surface_ctx::canonical_planet(&self.surface);
        let oil_chain = matches!(planet.as_str(), "aquilo" | "vulcanus")
            && recipe.ingredients.iter().chain(&recipe.products)
                .any(|amount| matches!(amount.name.as_str(), "heavy-oil" | "light-oil" | "petroleum-gas" | "lubricant"));
        let compact_chemical = s.machine == "oil-refinery"
            || (planet == "aquilo" && oil_chain && matches!(s.machine.as_str(), "cryogenic-plant" | "electromagnetic-plant"))
            || (s.machine == "chemical-plant"
                && (chemical || oil_chain || matches!(target, "platform-cargo" | "mall-cargo" | "sulfuric-acid")));
        if has_fluid && (assembler_with_ports || chemical_plant_with_solid_output || compact_chemical) {
            return self.chemical_cells(s, raw, prioritized_crack_fluids);
        }
        if s.machine == "rocket-silo" {
            let silo_target = if target == "platform-cargo" && s.outputs.contains_key("rocket-part") {
                "rocket-part"
            } else {
                target
            };
            return self.rocket_silos(s, silo_target, raw);
        }
        let data = self.data.clone();
        let recipe = &data.recipes[&s.recipe];
        let farm_seed = (s.machine == "biochamber").then(|| planetary::fruit_processing_seed(&s.recipe))
            .flatten().filter(|seed| *seed != target);
        let item = if let Some(seed) = farm_seed {
            s.outputs.keys().find(|name| name.as_str() != seed).expect("fruit processing produces pulp").clone()
        } else if s.outputs.contains_key(target) {
            target.to_string()
        } else if let Some(override_item) = recipe_overrides
            .iter()
            .find_map(|(k, v)| (v == &s.recipe && s.outputs.contains_key(k)).then(|| k.clone()))
        {
            override_item
        } else if let Some(solid) = recipe.products.iter().find(|a| a.kind == "item" && s.outputs.contains_key(&a.name)) {
            solid.name.clone()
        } else {
            s.outputs
                .keys()
                .next()
                .cloned()
                .unwrap_or_else(|| s.recipe.clone())
        };
        let rate = s.outputs.get(&item).copied().unwrap_or_default();
        let is_smelt = recipe.categories.iter().any(|x| x == "smelting");
        let kind = if is_smelt {
            "smelting"
        } else {
            match s.machine.as_str() {
                "foundry" => "sa_foundry",
                "electromagnetic-plant" => "sa_emp",
                "biochamber" => "sa_biochamber",
                "cryogenic-plant" => "sa_cryo",
                "chemical-plant" => "sa_chem_fluid",
                _ => "module",
            }
        };
        if kind == "module"
            && (s.inputs.len() > 6
                || recipe
                    .ingredients
                    .iter()
                    .chain(recipe.products.iter())
                    .any(|a| a.kind == "fluid"))
        {
            return Err(Error::Command(format!(
                "配方 {} 超出当前组装阵列的固体入口",
                s.recipe
            )));
        }
        if self.mine && !is_smelt {
            // Non-smelting recipes consume solid raw ingredients from the
            // bus. The solver has already removed inputs with enough supply.
            for (ingredient, &rate) in s.inputs.iter().filter(|(item, _)| raw.contains(*item)) {
                self.ensure_raw_lane(ingredient, rate)?;
            }
        }

        let mut parts = recipe
            .ingredients
            .iter()
            .map(|amount| amount.name.clone())
            .collect::<Vec<_>>();
        let mut other = if parts.len() > 2 {
            parts.split_off(2)
        } else {
            vec![]
        };
        let extra_z = if other.len() > 2 {
            other.split_off(2)
        } else {
            vec![]
        };
        const LONG: &str = "long-handed-inserter";
        let dual = extra_z.is_empty() && (!other.is_empty() || self.tech.entity_enabled(LONG, &data));
        let rows = |machines: i64| {
            let east = if dual { machines / 2 } else { 0 };
            (machines - east, east)
        };
        let mut count_total = s.machines;
        if kind == "module" {
            let per_arm = |items: &[String]| {
                items.iter().map(|name| s.inputs[name]).sum::<f64>() / s.machines_exact
            };
            let load_x = per_arm(&parts);
            let load_y = per_arm(&other);
            let load_z = per_arm(&extra_z);
            let load_out = s.outputs.values().sum::<f64>() / s.machines_exact;
            let near = data.inserter_of(&self.tier.inserter).unwrap().items_per_s(1);
            let far = data.inserters[LONG].items_per_s(1);
            let utilization = |capacity: f64, load: f64| {
                if load > 0.0 { capacity / load } else { 1.0 }
            };
            let ratio = |a, b| {
                1.0_f64
                    .min(utilization(near, a))
                    .min(utilization(far, b))
                    .min(utilization(far, load_z))
                    .min(utilization(near, load_out))
            };
            let west = ratio(load_x, load_y);
            let required = s.machines_exact - 1e-9;
            let minimum = if dual {
                let pair = west + ratio(load_y, load_x);
                let even = 2.0 * (required / pair).ceil();
                let odd = 2.0 * ((required - west).max(0.0) / pair).ceil() + 1.0;
                even.min(odd)
            } else {
                (required / west).ceil()
            };
            if !minimum.is_finite() || minimum >= i64::MAX as f64 {
                return Err(Error::Command(format!("{} 无法用选定的机械臂达到目标产率", s.recipe)));
            }
            count_total = count_total.max(minimum as i64);
            if count_total > s.machines {
                self.plan.warnings.push(format!(
                    "{} 按机械臂吞吐增加组装机 {} → {}",
                    s.recipe, s.machines, count_total
                ));
            }
        }
        if kind == "sa_foundry" {
            let mut spec = SaSpec::new(&s.recipe);
            (spec.machines, spec.rate, spec.target) = (s.machines, rate, Some(item.clone()));
            (spec.belt, spec.inserter) = (self.tier.belt.clone(), self.tier.inserter.clone());
            spec.aquilo_heat = crate::rules::surface_ctx::canonical_planet(&self.surface) == "aquilo";
            count_total = foundries_for_output(&spec, &data)?;
            if count_total > s.machines {
                self.plan.warnings.push(format!("{} 按出货能力增加铸造厂 {} → {}", s.recipe, s.machines, count_total));
            }
        }
        let row: Option<fn(&SaSpec, &GameData) -> Result<Layout>> = match kind {
            "sa_emp" => Some(build_emp_row),
            "sa_cryo" => Some(build_cryogenic_row),
            "sa_chem_fluid" => Some(build_chem_fluid_row),
            _ => None,
        };
        if let Some(row) = row {
            let mut spec = SaSpec::new(&s.recipe);
            (spec.machines, spec.rate, spec.target) = (s.machines, rate, Some(item.clone()));
            (spec.belt, spec.inserter) = (self.tier.belt.clone(), self.tier.inserter.clone());
            (spec.pole, spec.modules) = (self.tier.pole.clone(), s.modules.clone());
            (spec.beacons, spec.beacon_modules) = (self.beacons, s.beacon_modules.clone());
            spec.aquilo_heat = crate::rules::surface_ctx::canonical_planet(&self.surface) == "aquilo";
            count_total = machines_for_arms(&spec, &s.machine, &data, row)?;
            if count_total > s.machines {
                self.plan.warnings.push(format!("{} 按机械臂吞吐增加{} {} → {}", s.recipe,
                    if kind == "sa_emp" { "电磁工厂" } else if kind == "sa_cryo" { "低温工厂" } else { "化工厂" },
                    s.machines, count_total));
            }
        }
        let max_machines = if farm_seed.is_some() {
            1
        } else if target == "platform-cargo" && kind == "module" && dual {
            40
        } else if kind == "smelting" || (kind == "module" && dual) {
            24
        } else {
            ROW_MACHINES
        };
        let groups = (count_total + max_machines - 1) / max_machines;
        for i in 0..groups {
            let count = count_total / groups + i64::from(i < count_total % groups);
            let fraction = count as f64 / count_total as f64;
            let is_aquilo = crate::rules::surface_ctx::canonical_planet(&self.surface) == "aquilo";
            let params = if is_smelt {
                let mut p = json!(Smelting {
                    product: s.recipe.clone(),
                    furnaces: count,
                    furnace: s.machine.clone(),
                    fuel: "coal".into(),
                    modules: s.modules.clone(),
                    beacons: self.beacons,
                    beacon_modules: s.beacon_modules.clone(),
                    bus_inputs: recipe.ingredients.first().is_some_and(|a| !raw.contains(&a.name)),
                    shared_inlet: !is_aquilo,
                    one_side: false,
                    tiers: self.tier.clone()
                });
                if is_aquilo {
                    p["aquilo_heat"] = json!(true);
                }
                p
            } else if kind == "module" {
                let rates = |names: &[String]| -> IndexMap<String, f64> {
                    names
                        .iter()
                        .map(|i| (i.clone(), s.inputs[i] * fraction))
                        .collect()
                };
                let (west, east) = rows(count);
                json!(Chain {
                    product: item.clone(),
                    rate: rate * fraction,
                    stages: vec![Stage {
                        west: s.recipe.clone(),
                        east: None,
                        n_west: west,
                        n_east: east
                    }],
                    x_rates: rates(&parts),
                    y_rates: rates(&other),
                    z_rates: rates(&extra_z),
                    x_items: parts.clone(),
                    y_items: other.clone(),
                    z_items: extra_z.clone(),
                    assembler: s.machine.clone(),
                    long_inserter: LONG.into(),
                    out_inserter: self.tier.inserter.clone(),
                    modules: IndexMap::from([(s.recipe.clone(), s.modules.clone())]),
                    beacons: self.beacons,
                    beacon_modules: s.beacon_modules.clone(),
                    aquilo_heat: is_aquilo,
                    tiers: self.tier.clone()
                })
            } else {
                let mut spec = SaSpec::new(&s.recipe);
                spec.machines = count;
                spec.target = Some(item.clone());
                spec.rate = rate * fraction;
                spec.belt = self.tier.belt.clone();
                spec.inserter = self.tier.inserter.clone();
                spec.pole = self.tier.pole.clone();
                spec.modules = s.modules.clone();
                spec.beacons = self.beacons;
                spec.beacon_modules = s.beacon_modules.clone();
                let planet = crate::rules::surface_ctx::canonical_planet(&self.surface);
                if kind == "sa_biochamber" && item == "nutrients" && count == 1 && i == 0 && planet == "gleba" && self.mine {
                    spec.loop_return = true;
                }
                if let Some(seed) = farm_seed {
                    let crop_for_seed = if seed == "jellynut-seed" { "jellynut" } else { "yumako" };
                    let farm_count = self.plan.steps.iter().filter(|st| {
                        st.kind == "sa_ag_farm" && st.params.get("crop").and_then(Json::as_str) == Some(crop_for_seed)
                    }).count() as i64;
                    if self.mine && i >= farm_count {
                        spec.no_seed_return = true;
                    } else if self.mine
                        && matches!(s.recipe.as_str(), "yumako-processing" | "jellynut-processing")
                        && spec.machines < 2
                    {
                        // Size both seed-returning fruit processors to 2 biochambers (4 fast-inserter
                        // outputs) so yumako mash and jelly saturate bioflux + rocket-part plans
                        // simultaneously with 100% seed return and zero duplicate no-seed-return rows.
                        spec.machines = 2;
                    }
                }
                if kind == "sa_biochamber" && planet == "gleba" {
                    if s.recipe == "bioflux" && i == 0 && spec.machines < 2 {
                        // Two bioflux biochambers (4.0/s = 240/min) supply both nutrients-from-bioflux
                        // and dual agricultural-science-pack biochambers without starving science packs.
                        spec.machines = 2;
                    } else if s.recipe == "agricultural-science-pack" && spec.machines < 2 {
                        // Two agricultural-science-pack biochambers (1.5/s = 90/min) turn over the
                        // perishable export ring buffer in ~6-9 min so packs stay ~70% fresh even
                        // across long freighter turnaround intervals.
                        spec.machines = 2;
                    } else if s.recipe == "pentapod-egg" && spec.machines < 2 {
                        // Two pentapod-egg biochambers (480/min max nutrients -> ~32 net eggs/min
                        // -> ~48 packs/min) stay safely below nutrients-from-bioflux's ~832/min
                        // east lane even with tap priority, leaving >= 350/min for downstream fuel.
                        spec.machines = 2;
                    }
                }
                spec.aquilo_heat = is_aquilo;
                json!(spec)
            };
            let planned = production::layout(kind, &params, &self.data)?;
            let fuel_rate = if is_smelt && params["bus_inputs"] == true {
                planned.ports.iter().filter(|p| p.kind == "in" && p.name.ends_with(":fuel"))
                    .map(|p| p.rate).sum()
            } else {
                0.0
            };
            if fuel_rate > 0.0 {
                let available = self.available.entry("coal".into()).or_default();
                let reused = (*available).min(fuel_rate);
                *available -= reused;
                if fuel_rate - reused > 1e-6 {
                    self.ensure_raw_lane("coal", fuel_rate - reused)?;
                }
            }
            let mut step = PlanStep::new(
                &format!("s{}-{}", self.plan.steps.len() + 1, item),
                kind,
                &format!("{item} {:.3}/s", rate * fraction),
            );
            step.item = Some(item.clone());
            step.rate = rate * fraction;
            step.params = super::district::map(params);
            if item == target && final_output {
                step.params.insert("_to_end".into(), json!(true));
            }
            if kind == "module" && self.meters {
                step.params.insert("_meter_rate".into(), json!(step.rate));
                if !self.tech.researched("circuit-network") {
                    step.params.insert("_techs".into(), json!(["circuit-network"]));
                }
            } else if item == target && final_output {
                step.params.insert("_no_meter".into(), json!(true));
            }
            step.inputs = s
                .inputs
                .iter()
                .map(|(k, v)| (k.clone(), v * fraction))
                .collect();
            if fuel_rate > 0.0 {
                step.inputs.insert("coal".into(), fuel_rate);
            }
            step.outputs = s
                .outputs
                .iter()
                .map(|(k, v)| (k.clone(), v * fraction))
                .collect();
            step.power_kw = s.power_kw * count as f64 / s.machines as f64;
            step.needs = self
                .plan
                .steps
                .iter()
                .filter(|st| {
                    st.outputs.keys().any(|i| step.inputs.contains_key(i))
                        || (kind == "sa_biochamber"
                            && st.kind == "raw_lane"
                            && st.params.get("_nutrients_head") == Some(&json!(true)))
                })
                .map(|s| s.id.clone())
                .collect();
            self.add(step, planned, &[s.recipe.clone()]);
        }
        Ok(())
    }

    /// A consumer with its own gear or cable machines, as one module or several equal ones.
    fn direct_module(
        &mut self, s: Step, entry: super::direct_feed::Inline, target: &str, final_output: bool,
        raw: &HashSet<String>,
    ) -> Result<()> {
        let super::direct_feed::Inline { module, feeder } = entry;
        if self.mine {
            for (ingredient, &rate) in s.inputs.iter().filter(|(item, _)| raw.contains(*item)) {
                self.ensure_raw_lane(ingredient, rate)?;
            }
        }
        let item = module.product.clone();
        let parts = module.split(&self.data)
            .ok_or_else(|| Error::Command(format!("{item} 无法拆成直接递料产线")))?;
        for part in parts {
            let share = part.machines as f64 / module.machines as f64;
            let params = json!(part);
            let planned = production::layout("module", &params, &self.data)?;
            let mut step = PlanStep::new(
                &format!("s{}-{}", self.plan.steps.len() + 1, item),
                "module",
                &format!("{item} {:.3}/s", part.rate),
            );
            step.item = Some(item.clone());
            step.rate = part.rate;
            step.params = super::district::map(params);
            if item == target && final_output {
                step.params.insert("_to_end".into(), json!(true));
            }
            if self.meters {
                step.params.insert("_meter_rate".into(), json!(step.rate));
                if !self.tech.researched("circuit-network") {
                    step.params.insert("_techs".into(), json!(["circuit-network"]));
                }
            } else if item == target && final_output {
                step.params.insert("_no_meter".into(), json!(true));
            }
            step.inputs = s.inputs.iter().map(|(k, v)| (k.clone(), v * share)).collect();
            step.outputs = s.outputs.iter().map(|(k, v)| (k.clone(), v * share)).collect();
            step.power_kw = s.power_kw * part.machines as f64 / s.machines as f64
                + self.data.machine_of(&feeder.machine).and_then(|m| m.power_w).unwrap_or_default()
                    * part.feeders() as f64 / 1000.0;
            step.needs = self.plan.steps.iter()
                .filter(|st| st.outputs.keys().any(|i| step.inputs.contains_key(i)))
                .map(|st| st.id.clone())
                .collect();
            self.add(step, planned, &[s.recipe.clone(), feeder.recipe.clone()]);
        }
        Ok(())
    }

    fn add(&mut self, mut step: PlanStep, lay: Layout, recipes: &[String]) {
        if crate::rules::surface_ctx::canonical_planet(&self.surface) == "fulgora" {
            step.params.insert("_share_inputs".into(), json!(true));
        }
        step.entities = lay.entities.len() as i64;
        step.bom = lay.count().into_iter().collect();
        let mut necessary = recipes.to_vec();
        necessary.extend(step.bom.keys().cloned());
        step.research = self.tech.path_for_recipes(&necessary).techs;
        step.external = lay
            .ports
            .iter()
            .filter(|p| p.external)
            .map(|p| {
                let mut input=json!({"port":p.name,"items":p.items,"rate":p.rate});
                // The aggregate rate of a burner inlet includes both ore and fuel.
                if !p.split.is_empty() {
                    input["split"]=json!(p.split);
                }
                input
            })
            .collect();
        step.warnings = lay.warnings;
        for (name, count) in &step.bom {
            *self.plan.bom.entry(name.clone()).or_default() += count;
        }
        self.plan.power_kw += step.power_kw;
        let needs_mine = self.mine
            && step.params.get("_rock_harvest") != Some(&json!(true))
            && !step.external.is_empty()
            && step.external.iter().all(|p| {
                p["items"].as_array().unwrap().iter().all(|i| {
                    i.as_str().is_some_and(|i| self.data.resources.contains_key(i) && !self.data.is_fluid(i))
                })
            });
        if needs_mine {
            let mut mining =
                PlanStep::new(&format!("{}-mine", step.id), "mining", "开矿并接入外部端口");
            let ports: Vec<_> = step.external.iter().map(|p| p["port"].clone()).collect();
            let ores = step.external.iter().filter_map(|port| port["items"].as_array())
                .flatten().filter_map(Json::as_str).filter_map(|item| self.data.resources.get(item));
            let need_big = ores.clone().any(|resource| resource.category == "hard-solid")
                || (crate::rules::surface_ctx::canonical_planet(&self.surface) == "fulgora"
                    && self.tech.entity_enabled("big-mining-drill", &self.data));
            let drill = if need_big { "big-mining-drill" } else { "electric-mining-drill" };
            mining.research = self.tech.path_for_recipes(&[drill.into()]).techs;
            if ores.clone().any(|resource| resource.fluid.is_some())
                && self.tech.techs.contains_key("uranium-mining")
                && !self.tech.researched("uranium-mining")
            {
                mining.research.push("uranium-mining".into());
            }
            mining.params = super::district::map(
                json!({"for":step.id,"ports":ports,"belt":self.tier.belt,"pole":self.tier.pole,
                "drill":drill}),
            );
            mining.needs.push(step.id.clone());
            self.plan.steps.push(step);
            self.plan.steps.push(mining);
        } else {
            self.plan.steps.push(step);
        }
    }

    fn research_lab(&self, pack_count: usize) -> &'static str {
        if pack_count > 6 && self.tech.recipe_enabled(biolab::LAB)
            && self.data.recipe_allowed_on(biolab::LAB, &self.surface)
        {
            biolab::LAB
        } else {
            biolab::STANDARD_LAB
        }
    }

    fn labs(&mut self, labs: i64, mut packs: Vec<String>, rates: IndexMap<String, f64>) -> Result<()> {
        let mut tiers = self.tier.clone();
        packs.sort_by_key(|pack| self.data.lab_inputs.iter().position(|input| input == pack).unwrap_or(usize::MAX));
        let lab = self.research_lab(packs.len());
        if packs.len() > 6 && self.tech.entity_enabled("medium-electric-pole", &self.data)
            && self.data.poles.contains_key("medium-electric-pole")
        {
            tiers.pole = "medium-electric-pole".into();
        }
        let has_agri = packs.iter().any(|p| p == "agricultural-science-pack");
        let chain = if has_agri
            && self.tech.entity_enabled("bulk-inserter", &self.data)
            && self.data.inserters.contains_key("bulk-inserter")
        {
            "bulk-inserter".into()
        } else if self.tech.entity_enabled("fast-inserter", &self.data) {
            "fast-inserter".into()
        } else {
            tiers.inserter.clone()
        };
        let (kind, name, params) = if lab == biolab::LAB {
            ("sa_biolab", "生物实验室", json!(Biolabs {
                labs, packs, rates: rates.clone(), chain_inserter: chain, tiers,
                modules: vec![], spoilage_purge: true,
            }))
        } else {
            ("lab_chain", "研究中心", json!(Labs {
                labs, packs, rates: rates.clone(), chain_inserter: chain, tiers,
            }))
        };
        let layout = production::layout(kind, &params, &self.data)?;
        let mut step = PlanStep::new(
            &format!("s{}-labs", self.plan.steps.len() + 1),
            kind,
            &format!("{labs} 台{name}"),
        );
        step.params = super::district::map(params);
        step.params.insert("_share_inputs".into(), json!(true));
        step.inputs = rates;
        step.power_kw = self.data.machine_of(lab).and_then(|m| m.power_w).unwrap_or_default()
            * labs as f64 / 1000.0;
        step.needs = self
            .plan
            .steps
            .iter()
            .filter(|s| s.outputs.keys().any(|pack| step.inputs.contains_key(pack)))
            .map(|s| s.id.clone())
            .collect();
        self.add(step, layout, &[lab.into()]);
        Ok(())
    }

    fn uranium_processing(&mut self, solution: Step, target: &str) -> Result<()> {
        let ore_rate = solution.inputs[nuclear::ORE];
        let mut own_ore = self.bus.as_ref().is_none_or(|bus| {
            !bus.lanes.iter().any(|lane| lane.item == nuclear::ORE && !lane.has_key()
                && lane.supply - lane.demand >= ore_rate)
        });
        let needs_uranium_trigger = !self.instant_research
            && self.mine
            && own_ore
            && self.tech.techs.get(nuclear::PROCESSING).is_some_and(|tech| {
                !tech.researched && tech.trigger.as_deref() == Some("mine-entity")
            });
        let mut raw_ore_step: Option<String> = None;
        if needs_uranium_trigger {
            // `uranium-processing` unlocks `centrifuge` via `mine-entity: uranium-ore`.
            // Place a `raw_lane` + `mining` step FIRST (requiring only `uranium-mining`) so
            // drills can mine uranium ore (fed by sulfuric acid) and trigger `uranium-processing`
            // without a circular dependency on the centrifuge step.
            let before = self.plan.steps.len();
            self.raw_lane(nuclear::ORE, ore_rate)?;
            for s in &mut self.plan.steps[before..] {
                if s.kind == "raw_lane" && raw_ore_step.is_none() {
                    raw_ore_step = Some(s.id.clone());
                } else if s.kind == "mining" {
                    s.params.insert("_power_for_research".into(), json!(true));
                }
            }
            own_ore = false;
        }
        let mut left = solution.machines.max(1);
        while left > 0 {
            let n = left.min(16);
            let spec = nuclear::Uranium {
                centrifuges: n,
                tiers: self.tier.clone(),
                modules: solution.modules.clone(),
                chest: "steel-chest".into(),
                external_ore: own_ore,
            };
            let layout = nuclear::uranium(&spec, &self.data)?;
            let mut step = PlanStep::new(&format!("s{}-uranium", self.plan.steps.len() + 1),
                "uranium", "铀矿离心处理与 U-238 溢出缓存");
            step.params = district::map(json!(spec));
            let fraction = n as f64 / solution.machines.max(1) as f64;
            if !own_ore {
                step.inputs.insert(nuclear::ORE.into(), ore_rate * fraction);
            }
            if let Some(ref raw_id) = raw_ore_step {
                step.needs.push(raw_id.clone());
            }
            step.outputs = solution.outputs.iter().map(|(item, rate)| (item.clone(), rate * fraction)).collect();
            let item = if step.outputs.contains_key(target) { target } else { "uranium-235" };
            step.rate = step.outputs.get(item).copied().unwrap_or_default();
            step.item = Some(item.into());
            step.power_kw = solution.power_kw * fraction;
            step.params.insert("_no_meter".into(), json!(true));
            self.add(step, layout, &[nuclear::PROCESSING.into()]);
            left -= n;
        }
        Ok(())
    }

    fn enrichment(&mut self, solution: Step, target: &str, final_output: bool) -> Result<()> {
        const U235: &str = "uranium-235";
        const U238: &str = "uranium-238";
        let net_u235 = solution.outputs[U235] - solution.inputs[U235];
        let net_u238 = solution.inputs[U238] - solution.outputs[U238];
        if net_u235 <= 0.0 || net_u238 <= 0.0 {
            return Err(Error::Value("浓缩配方的净流入和流出无效".into()));
        }
        let machine = self.data.machine_of("centrifuge")
            .ok_or_else(|| Error::Key("centrifuge".into()))?;
        let recipe = &self.data.recipes[nuclear::KOVAREX];
        let effect = self.data.effect(&solution.modules, Some("centrifuge"),
            Some(nuclear::KOVAREX), &[], None, 0)?;
        let wanted = (solution.crafts_per_s * recipe.time / (machine.speed * effect.speed_mult()) - 1e-9)
            .ceil().max(1.0);
        let cycles_per_machine = machine.speed * effect.speed_mult() / recipe.time;
        let loop_rate = recipe.gross(effect.productivity).values().sum::<f64>() * cycles_per_machine;
        let row_cap = (self.data.belts[&self.tier.belt].items_per_s / loop_rate).floor() as i64;
        let cap = row_cap.min(16);
        if !wanted.is_finite() || cap < 1 || wanted > (64 * cap) as f64 {
            return Err(Error::Command("科瓦雷克斯目标超出独立循环带的能力".into()));
        }
        let build = wanted as i64;
        let available_seed = self.available.get(U235).copied().unwrap_or_default()
            + self.plan.steps.iter().map(|step| step.outputs.get(U235).copied().unwrap_or_default()).sum::<f64>();
        let required_seed_rate = (build+cap-1).div_euclid(cap) as f64 * 0.001;
        if available_seed < required_seed_rate {
            self.exclude_recipes.push(nuclear::KOVAREX.into());
            let result = self.production_rates(U235, required_seed_rate - available_seed, false, None);
            self.exclude_recipes.pop();
            result?;
        }
        let mut left = build;
        while left > 0 {
            let n = left.min(cap);
            let fraction = n as f64 / wanted;
            let spec = nuclear::Kovarex {
                centrifuges: n, tiers: self.tier.clone(), modules: solution.modules.clone(),
                in_rate: Some(net_u238*fraction), out_rate: Some(net_u235*fraction),
            };
            let layout = nuclear::kovarex(&spec,&self.data)?;
            let mut step = PlanStep::new(&format!("s{}-kovarex",self.plan.steps.len()+1),
                "kovarex","科瓦雷克斯浓缩与种料循环");
            step.params = district::map(json!(spec));
            step.params.insert("_no_meter".into(),json!(true));
            if final_output && target == U235 {
                step.params.insert("_to_end".into(),json!(true));
            }
            step.item = Some(U235.into());
            step.rate = net_u235*fraction;
            for port in &layout.ports {
                let rates = if port.kind == "in" { &mut step.inputs } else { &mut step.outputs };
                rates.insert(port.items[0].clone(), port.rate);
            }
            step.power_kw = n as f64 * self.data.machine_of("centrifuge").and_then(|m| m.power_w)
                .unwrap_or_default() * effect.power_mult() / 1000.0;
            step.needs = self.plan.steps.iter().filter(|prior| prior.outputs.contains_key(U235)
                || prior.outputs.contains_key(U238)).map(|prior| prior.id.clone()).collect();
            let mut recipes = solution.modules.clone();
            recipes.push(nuclear::KOVAREX.into());
            self.add(step,layout,&recipes);
            left -= n;
        }
        self.plan.warnings.push("科瓦雷克斯每台离心机首次启动需要 40 块 U-235，可从上游铀处理累积或预装".into());
        Ok(())
    }

    fn nuclear(&mut self, target_mw: f64, args: &Json) -> Result<()> {
        let reprocess = self.data.recipes.contains_key(nuclear::REPROCESS)
            && args["reprocess"].as_bool().unwrap_or_else(|| self.tech.recipe_enabled(nuclear::REPROCESS));
        let spec = Nuclear::sized(target_mw, self.tier.clone(), reprocess, args["smart_fuel"] == true);
        let mw = spec.max_mw()?;
        self.plan.product = format!("nuclear:{mw}mw");
        self.plan.rate = mw;
        if target_mw > mw + 1e-6 {
            self.plan.warnings.push(format!("单座核电站额定 {mw} MW，剩余功率需要另建"));
        }
        self.plan.warnings.push("启动时铀矿、离心机和机械臂需要现有电源，再用首批燃料棒让核电接管".into());
        self.recipe_overrides.insert("uranium-235".into(), nuclear::PROCESSING.into());
        self.recipe_overrides.insert("uranium-238".into(), nuclear::PROCESSING.into());
        let fuel_rate = spec.fuel_per_s();
        let existing_fuel = self.available.get(nuclear::FUEL).copied().unwrap_or_default();
        if fuel_rate - existing_fuel > 1e-7 {
            self.production(nuclear::FUEL, fuel_rate - existing_fuel, false)?;
        }
        for fuel in self.plan.steps.iter_mut().filter(|step| step.item.as_deref() == Some(nuclear::FUEL)) {
            fuel.params.shift_remove("_meter_rate");
            fuel.params.insert("_no_meter".into(), json!(true));
        }
        let mines: Vec<_> = self.unfed_uranium_mines().into_iter().map(|(id, _)| id).collect();
        if !mines.is_empty() {
            self.nuclear_acid(&mines)?;
        }

        let belt_spec = |item: &str, rate: f64| json!({
            "item":item,"rate":rate,"belt":self.tier.belt,"pole":self.tier.pole
        });
        let fuel = belt_spec(nuclear::FUEL, fuel_rate);
        let reclaim = belt_spec("uranium-238", fuel_rate * 0.6);
        let mut export = PlanStep::new("nuclear-fuel-export","bus_export","从总线导出铀燃料棒");
        export.params = district::map(fuel.clone());
        export.inputs.insert(nuclear::FUEL.into(), fuel_rate);
        export.needs = self.plan.steps.iter().filter(|step| step.item.as_deref() == Some(nuclear::FUEL))
            .map(|step| step.id.clone()).collect();
        self.add(export, production::layout("bus_export", &fuel, &self.data)?, &[]);

        let layout = nuclear::build(&spec, &self.data)?;
        let mut plant = PlanStep::new("nuclear-plant","nuclear",&format!("建造 {mw} MW 核电站"));
        plant.params = district::map(json!(spec));
        let mut recipes = vec![];
        if reprocess {
            recipes.push(nuclear::REPROCESS.into());
        }
        if spec.smart_fuel {
            plant.params.insert("_techs".into(), json!(["circuit-network"]));
        }
        self.add(plant, layout, &recipes);
        self.plan.steps.push(fluid_step_for("nuclear-plant", &["water"]));
        self.plan.steps.push(belt_link_for("nuclear-fuel-line", "nuclear-fuel-export", "out",
            "nuclear-plant", "fuel", &self.tier.belt));
        if reprocess {
            let mut intake = PlanStep::new("nuclear-u238-return","raw_lane","接收回收的 U-238");
            intake.params = district::map(reclaim.clone());
            intake.outputs.insert("uranium-238".into(),fuel_rate * 0.6);
            self.add(intake, production::layout("raw_lane",&reclaim,&self.data)?, &[]);
            self.plan.steps.push(belt_link_for("nuclear-reprocess-return","nuclear-plant","out_u238",
                "nuclear-u238-return","in",&self.tier.belt));
        }
        Ok(())
    }

    fn unfed_uranium_mines(&self) -> Vec<(String, f64)> {
        if !self.mine {
            return Vec::new();
        }
        let fed: HashSet<&str> = self
            .plan
            .steps
            .iter()
            .filter(|s| s.kind == "fluid")
            .filter_map(|s| s.params.get("for").and_then(Json::as_str))
            .collect();
        self.plan
            .steps
            .iter()
            .filter(|step| step.kind == "mining" && !fed.contains(step.id.as_str()))
            .filter_map(|step| {
                let parent_id = step.params.get("for").and_then(Json::as_str)?;
                let parent = self.plan.step(parent_id)?;
                if parent.kind == "uranium" {
                    let rate: f64 = parent
                        .external
                        .iter()
                        .filter_map(|p| p["rate"].as_f64())
                        .sum();
                    Some((step.id.clone(), rate.max(0.5)))
                } else if parent.kind == "raw_lane" && parent.outputs.contains_key(nuclear::ORE) {
                    let rate = parent.outputs.get(nuclear::ORE).copied().unwrap_or(0.5);
                    Some((step.id.clone(), rate.max(0.5)))
                } else {
                    None
                }
            })
            .collect()
    }

    fn ensure_uranium_acid_production(&mut self) -> Result<Vec<String>> {
        let mines = self.unfed_uranium_mines();
        if mines.is_empty() {
            return Ok(Vec::new());
        }
        let ore = self
            .data
            .resources
            .get(nuclear::ORE)
            .ok_or_else(|| Error::Key(nuclear::ORE.into()))?;
        let Some(fluid) = ore.fluid.clone() else {
            return Ok(Vec::new());
        };
        if fluid != "sulfuric-acid" {
            return Err(Error::Command(format!(
                "当前铀矿流体 {fluid} 没有可用的供应规划"
            )));
        }
        let per_drill = crate::geometry::templates::mining::drill_rate(
            nuclear::ORE,
            "electric-mining-drill",
            &self.data,
        )?;
        let ore_rate: f64 = mines
            .iter()
            .map(|(_, rate)| (*rate / per_drill).ceil().max(1.0) * per_drill)
            .sum();
        let acid_rate = (ore_rate * ore.fluid_amount / 10.0 * 1.5).max(0.5);
        let has_oil_cell = self.plan.steps.iter().any(|s| {
            s.kind == "chemical_cell"
                && matches!(
                    s.params.get("recipe").and_then(Json::as_str),
                    Some("advanced-oil-processing" | "coal-liquefaction")
                )
        });
        let saved_excl = self.exclude_recipes.clone();
        if !has_oil_cell {
            self.exclude_recipes
                .extend(["advanced-oil-processing".into(), "coal-liquefaction".into()]);
        }
        let before_steps = self.plan.steps.len();
        let res = self.production(&fluid, acid_rate, false);
        self.exclude_recipes = saved_excl;
        res?;
        for step in &mut self.plan.steps[before_steps..] {
            if step.kind == "chemical_cell" && step.outputs.contains_key(&fluid) {
                step.params.insert("_uranium_acid_source".into(), json!(true));
            }
        }
        Ok(mines.into_iter().map(|(id, _)| id).collect())
    }

    fn attach_uranium_acid_feeds(
        &mut self,
        mines: &[String],
        networks: &std::collections::BTreeMap<String, super::chemical_network::Manifold>,
        dependencies: &[String],
    ) -> Result<()> {
        let dedicated = super::chemical_network::uranium_acid_sources(&self.plan.steps, &self.data)?;
        let sources = if !dedicated.is_empty() {
            dedicated
        } else {
            networks
                .get("sulfuric-acid")
                .ok_or_else(|| Error::Command("没有硫酸产线出口".into()))?
                .sources
                .clone()
        };
        for mine in mines {
            let needs_power = self
                .plan
                .step(mine)
                .is_some_and(|s| s.params.get("_power_for_research") == Some(&json!(true)));
            let mut supply = fluid_step_for(mine, &["fluid"]);
            supply.needs.extend(dependencies.iter().cloned());
            supply.needs.extend(sources.iter().map(|end| end.step.clone()));
            supply.params.insert("from".into(), json!(sources));
            if needs_power {
                supply.params.insert("_power_for_research".into(), json!(true));
            }
            self.plan.steps.push(supply);
        }
        Ok(())
    }

    fn nuclear_acid(&mut self, mines: &[String]) -> Result<()> {
        let ore = self.data.resources.get(nuclear::ORE).ok_or_else(|| Error::Key(nuclear::ORE.into()))?;
        let Some(fluid) = ore.fluid.clone() else { return Ok(()) };
        if fluid != "sulfuric-acid" {
            return Err(Error::Command(format!("当前铀矿流体 {fluid} 没有可用的供应规划")));
        }
        let per_drill = crate::geometry::templates::mining::drill_rate(nuclear::ORE, "electric-mining-drill", &self.data)?;
        let ore_rate: f64 = self.plan.steps.iter()
            .filter(|step| step.kind == "uranium").flat_map(|step| &step.external)
            .filter_map(|port| port["rate"].as_f64())
            .map(|rate| (rate/per_drill).ceil() * per_drill).sum();
        let acid_rate = (ore_rate * ore.fluid_amount / 10.0 * 1.5).max(0.5);
        self.exclude_recipes.extend(["advanced-oil-processing".into(),"coal-liquefaction".into()]);
        self.production(&fluid, acid_rate, false)?;
        let networks = super::chemical_network::describe(&self.plan.steps, &self.data)?;
        let (connections, blocked) = super::chemical_network::construction_steps(&self.plan.steps, &networks);
        let unresolved: Vec<_> = blocked.iter().filter(|item| *item != &fluid
            && !matches!(item.as_str(), "crude-oil" | "water")).collect();
        if !unresolved.is_empty() {
            return Err(Error::Command(format!("核电硫酸供应缺少独立管网 {unresolved:?}")));
        }
        let start = self.plan.steps.len();
        self.plan.steps.extend(connections.into_iter().filter(|step| step.kind == "chemical_manifold"));
        self.add_chemical_sources(&networks)?;
        let dependencies: Vec<_> = self.plan.steps[start..].iter().map(|step| step.id.clone()).collect();
        self.attach_uranium_acid_feeds(mines, &networks, &dependencies)
    }

    fn power(&mut self, mw: f64, kind: &str) -> Result<()> {
        if matches!(kind, "steam" | "auto") {
            let engine_w = self.data.power.steam_engine.max_power_w;
            let requested =
                (mw * 1e6 / (2.0 * engine_w) - 1e-9).ceil().max(1.0) as i64;
            let pump_cap =
                (self.data.power.offshore_pump.water_per_s / self.data.power.steam_per_boiler() + 1e-9)
                    .floor() as i64;
            // Cap each steam unit at 10 boilers (18 MW, 36x15 shoreline footprint, 4.5 coal/s)
            // instead of a monolithic 20-boiler (72x15) slab so real Nauvis shorelines and coal
            // patches place reliably; larger targets split cleanly into multiple shoreline units.
            let unit_cap = pump_cap.min(10).max(1);
            let max_total = unit_cap * 4;
            let mut left = requested.min(max_total);
            if requested > left {
                self.plan.warnings.push(format!(
                    "单次规划最多编排 {left} 台锅炉（4 座 18 MW 蒸汽电站），目标需要 {requested} 台"
                ));
            }
            let mut tiers = self.tier.clone();
            tiers.inserter = "burner-inserter".into();
            while left > 0 {
                let boilers = left.min(unit_cap).max(1);
                left -= boilers;
                let unit_mw = boilers as f64 * 2.0 * engine_w / 1e6;
                let params = json!(Steam {
                    boilers,
                    fuel: "coal".into(),
                    tiers: tiers.clone(),
                });
                let layout = production::layout("power", &params, &self.data)?;
                let mut step = PlanStep::new(
                    &format!("s{}-power", self.plan.steps.len() + 1),
                    "power",
                    &format!("建设 {unit_mw:.2} MW 蒸汽发电设施"),
                );
                step.params = super::district::map(params);
                self.add(step, layout, &[]);
            }
            return Ok(());
        }
        if kind == "solar" && crate::rules::surface_ctx::canonical_planet(&self.surface) != "nauvis" {
            let blocks = solar_blocks(mw * 1000.0, Sun::on(&self.surface, &self.data))?;
            if blocks > 1 {
                return (0..blocks).try_for_each(|_| self.power(mw / blocks as f64, kind));
            }
        }
        let (step_kind, params) = match kind {
            "solar" => (
                "solar",
                json!(solar_spec_for_kw(mw * 1000.0, SUBSTATION, Sun::on(&self.surface, &self.data))?),
            ),
            "nuclear" => ("nuclear", json!(Nuclear::sized(mw,self.tier.clone(),false,false))),
            "vulcanus_acid" | "heating_tower" | "fulgora_lightning" | "fusion" => {
                let template = match kind {
                    "vulcanus_acid" => "vulcanus_acid_power",
                    "heating_tower" => "heating_tower_power",
                    "fulgora_lightning" => "fulgora_lightning_power",
                    _ => "fusion_power",
                };
                (template, json!(SpacePower {
                    target_mw: mw,
                    tiers: self.tier.clone(),
                    aquilo_heat: Some(crate::rules::surface_ctx::canonical_planet(&self.surface) == "aquilo"),
                    use_collector: self.tech.recipe_enabled("lightning-collector"),
                    fuel_item: (template == "heating_tower_power"
                        && crate::rules::surface_ctx::canonical_planet(&self.surface) == "aquilo")
                        .then(|| "solid-fuel".into()),
                    long_inserter: None,
                    acid_steam_engine: template == "vulcanus_acid_power" && !self.tech.recipe_enabled("steam-turbine"),
                    acid_startup_solar: template == "vulcanus_acid_power",
                    acid_plants_by_inserter: template == "vulcanus_acid_power",
                }))
            }
            _ => return Err(Error::Command(format!("发电模板 {kind} 尚未接入"))),
        };
        let layout = production::layout(step_kind, &params, &self.data)?;
        let mut step = PlanStep::new(
            &format!("s{}-{step_kind}", self.plan.steps.len() + 1),
            step_kind,
            &format!("建设 {mw:.2} MW 发电设施"),
        );
        step.params = super::district::map(params);
        let recipes: Vec<String> = layout.entities.iter().filter_map(|entity| entity.recipe.clone()).collect();
        let power_water = (step_kind == "nuclear"
            || (step_kind == "heating_tower_power" && crate::rules::surface_ctx::canonical_planet(&self.surface) == "gleba"))
            .then(|| step.id.clone());
        let acid = (step_kind == "vulcanus_acid_power").then(||step.id.clone());
        self.add(step, layout, &recipes);
        if let Some(id) = power_water {
            self.plan.steps.push(fluid_step_for(&id, &["water"]));
        }
        if let Some(id) = acid {
            if self.mine {
                let mut calcite = PlanStep::new(&format!("{id}-calcite"), "mining", "接入电站的方解石");
                calcite.needs.push(id.clone());
                calcite.params = district::map(json!({"for":id,"ports":["calcite"],
                    "belt":self.tier.belt,"pole":self.tier.pole,"drill":"electric-mining-drill"}));
                self.plan.steps.push(calcite);
            }
            self.plan.steps.push(fluid_step_for(&id, &["sulfuric-acid"]));
        }
        Ok(())
    }
}

fn fluid_step_for(id: &str, ports: &[&str]) -> PlanStep {
    let mut step = PlanStep::new(&format!("{id}-fluid"), "fluid", "接入外部流体");
    step.needs.push(id.into());
    step.params = district::map(json!({"for":id,"ports":ports}));
    step
}

fn scrap_source(item: &str) -> Option<(&'static str,f64)> {
    [planetary::SCRAP,"iron-gear-wheel","low-density-structure","processing-unit","advanced-circuit","concrete"]
        .into_iter().find_map(|input| planetary::yields(input)?.1.iter()
            .find(|(name,_)| *name==item).map(|(_,n)|(input,*n)))
}

fn belt_link_for(id: &str, from: &str, from_port: &str, to: &str, to_port: &str, belt: &str) -> PlanStep {
    let mut link = PlanStep::new(id, "belt_link", "连接外部传送带");
    link.params = district::map(json!({"from":from,"from_port":from_port,"to":to,"to_port":to_port,"belt":belt}));
    link.needs.extend([from.into(),to.into()]);
    link
}

#[cfg(test)]
mod pack_import_tests {
    use super::*;

    #[test]
    fn imports_only_packs_the_bus_lacks_that_another_district_can_spare() {
        let packs: Vec<String> = ["automation-science-pack", "logistic-science-pack", "chemical-science-pack"]
            .into_iter().map(str::to_owned).collect();
        let available = IndexMap::from([
            ("automation-science-pack".to_string(), 0.3),
            ("logistic-science-pack".to_string(), 0.0),
        ]);
        let got = pack_imports(packs.iter(), &available, |pack| match pack {
            "automation-science-pack" => Some((1.0, "bus-red".into())),
            "logistic-science-pack" => Some((0.01, "bus-green".into())),
            "chemical-science-pack" => Some((0.25, "bus-blue-yard".into())),
            _ => None,
        });
        // Red is local already; green elsewhere is too thin to be worth a link.
        assert_eq!(got, IndexMap::from([
            ("chemical-science-pack".to_string(), (0.25, "bus-blue-yard".to_string())),
        ]));
        assert!(pack_imports(packs.iter(), &available, |_| None).is_empty());
    }

    #[test]
    fn only_bus_module_steps_count_toward_room() {
        for kind in ["module", "smelting", "chemical_cell", "lab_chain", "raw_lane", "sa_foundry"] {
            assert!(takes_bus_slot(kind), "{kind}");
        }
        for kind in ["research", "mining", "fluid", "external_lane", "belt_link", "chemical_manifold", "terrain"] {
            assert!(!takes_bus_slot(kind), "{kind}");
        }
    }
}

#[cfg(test)]
mod rocket_silo_planning_tests {
    use super::*;

    #[test]
    fn auto_power_requires_all_solar_template_equipment() {
        let partial = TechState::from_export(&json!({}), &json!({"solar-panel": {"e": true}}));
        assert_eq!(generation_kind("auto", "nauvis", &partial, false), "steam");
        assert_eq!(generation_kind("auto", "nauvis", &TechState::everything(), false), "solar");
        assert_eq!(generation_kind("steam", "nauvis", &TechState::everything(), true), "steam");
    }

    #[test]
    fn initial_blue_science_excludes_recipes_requiring_blue_science() {
        let tech = TechState::from_export(&json!({
            "oil-processing": {"u": ["basic-oil-processing"]},
            "advanced-oil-processing": {
                "p": ["oil-processing"], "i": [["chemical-science-pack", 1]],
                "u": ["advanced-oil-processing", "heavy-oil-cracking", "light-oil-cracking"]
            },
            "coal-liquefaction": {
                "p": ["advanced-oil-processing"], "u": ["coal-liquefaction", "simple-coal-liquefaction"]
            }
        }), &json!({}));
        let data = crate::rules::gamedata::bundled_space_age();
        let mut request = SolveRequest::new("chemical-science-pack", 0.5);
        request.surface = Some("nauvis".into());
        request.exclude_recipes = science_pack_cycles(&tech, &request.product);
        assert!(request.exclude_recipes.iter().any(|recipe| recipe == "coal-liquefaction"));
        let result = solver::solve_closed_oil(&request, &data).unwrap();
        assert!(result.step("basic-oil-processing").is_some(), "{:?}", result.steps);
        assert!(result.step("advanced-oil-processing").is_none());
    }

    #[test]
    fn grenade_plan_supplies_coal_before_the_assembler() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut compiler = Compiler {
            data, tech: Arc::new(TechState::everything()), bus: None, plan: Plan::new("p1", "grenade", 0.25),
            tier: Tiers::default(), available: IndexMap::new(), mine: true, modules: "none".into(),
            meters: false, beacons: false, assembler: "assembling-machine-2".into(),
            furnace: "steel-furnace".into(), surface: "nauvis".into(), recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(), instant_research: false, has_landing_pad: false,
        };
        compiler.production("grenade", 0.25, true).unwrap();
        let steps = &compiler.plan.steps;
        let index = steps.iter().position(|step| step.item.as_deref() == Some("grenade")).unwrap();
        let demand = steps[index].inputs["coal"];
        let source = steps[..index].iter().find(|step| step.kind == "raw_lane"
            && step.outputs.get("coal").is_some_and(|rate| *rate >= demand)).unwrap();
        assert!(steps[index].needs.contains(&source.id));
        assert!(steps[..index].iter().any(|step| step.kind == "mining" && step.needs.contains(&source.id)));
    }

    #[test]
    fn gleba_science_uses_pulp_and_routes_both_kinds_of_seed_back_to_farms() {
        let mut compiler = Compiler {
            data: crate::rules::gamedata::bundled_space_age(), tech: Arc::new(TechState::everything()),
            bus: None, plan: Plan::new("p1", "agricultural-science-pack", 0.08),
            tier: Tiers::default(), available: IndexMap::new(), mine: true, modules: "none".into(),
            meters: false, beacons: false, assembler: "assembling-machine-2".into(),
            furnace: "steel-furnace".into(), surface: "gleba".into(), recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(), instant_research: false, has_landing_pad: false,
        };
        compiler.production("agricultural-science-pack", 0.08, true).unwrap();
        compiler.reconnect_farm_seeds();
        for (crop, pulp) in [("jellynut", "jelly"), ("yumako", "yumako-mash")] {
            let farm = compiler.plan.steps.iter().find(|step| step.kind == "sa_ag_farm"
                && step.params["crop"] == crop).unwrap();
            let link = compiler.plan.steps.iter().find(|step| step.kind == "belt_link"
                && step.params["to"] == farm.id.as_str()).unwrap();
            let processor = compiler.plan.step(link.params["from"].as_str().unwrap()).unwrap();
            assert_eq!(processor.item.as_deref(), Some(pulp));
            assert_eq!(link.params["from_port"], "out_seed");
            assert_eq!(link.params["to_port"], "in_seed");
            let layout = production::layout(&processor.kind, &json!(processor.params), &compiler.data).unwrap();
            let port = layout.ports.iter().find(|port| port.name == "out_seed").unwrap();
            assert_eq!(port.items, vec![format!("{crop}-seed")]);
            assert!(port.external && !layout.occupied(port.outside()));
            assert_eq!(farm.params["_field_outpost"], json!(true));
            let raw_id = farm.params["_harvest_target"].as_str().unwrap();
            let harvest_link = compiler.plan.steps.iter().find(|step| {
                step.kind == "belt_link"
                    && step.params["from"] == farm.id.as_str()
                    && step.params["to"] == raw_id
            }).unwrap();
            assert_eq!(harvest_link.params["from_port"], "out");
            assert_eq!(harvest_link.params["to_port"], "in");
        }
        let nut_head = compiler.plan.steps.iter().find(|step| {
            step.kind == "raw_lane" && step.params.get("_nutrients_head") == Some(&json!(true))
        }).expect("Gleba biochamber plan should emit a nutrients raw_lane head");
        let nut_loop = compiler.plan.steps.iter().find(|step| {
            step.kind == "belt_link" && step.params["to"] == nut_head.id.as_str()
        }).expect("Gleba biochamber plan should loop nutrients back to bus head");
        assert_eq!(nut_loop.params["from_port"], "out_loop");
        assert_eq!(nut_loop.params["to_port"], "in");
        let egg_step = compiler.plan.steps.iter().find(|step| {
            step.kind == "sa_biochamber" && step.params.get("recipe") == Some(&json!("pentapod-egg"))
        }).expect("Gleba science plan should contain pentapod-egg biochamber");
        let egg_layout = production::layout(&egg_step.kind, &json!(egg_step.params), &compiler.data).unwrap();
        assert!(egg_layout.entities.iter().any(|e| e.role == "egg-return"),
            "pentapod-egg biochamber should include self-recycle inserter");
    }

    #[test]
    fn aquilo_cryogenics_have_a_local_fuel_recipe_without_heavy_oil_overflow() {
        let mut compiler = Compiler {
            data: crate::rules::gamedata::bundled_space_age(), tech: Arc::new(TechState::everything()),
            bus: None, plan: Plan::new("p1", "cryogenic-science-pack", 0.05),
            tier: Tiers::default(), available: IndexMap::new(), mine: true, modules: "none".into(),
            meters: false, beacons: false, assembler: "assembling-machine-2".into(),
            furnace: "steel-furnace".into(), surface: "aquilo".into(), recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(), instant_research: false, has_landing_pad: false,
        };
        compiler.production("cryogenic-science-pack", 0.05, true).unwrap();
        compiler.finish_chemistry("cryogenic-science-pack").unwrap();
        assert!(compiler.plan.steps.iter().any(|step| step.params.get("recipe")
            .and_then(Json::as_str) == Some("solid-fuel-from-ammonia")));
        let heavy_oil: f64 = compiler.plan.steps.iter().map(|step| {
            step.outputs.get("heavy-oil").copied().unwrap_or_default()
                - step.inputs.get("heavy-oil").copied().unwrap_or_default()
        }).sum();
        assert!(heavy_oil.abs() < 1e-8, "unbalanced heavy oil: {heavy_oil}");
    }

    #[test]
    fn production_uses_fluid_cells_for_recipes_with_solid_outputs() {
        for (product, machine) in [
            ("tungsten-carbide", "assembling-machine-2"),
            ("carbon", "chemical-plant"),
        ] {
            check_fluid_cell(product, machine);
        }
    }

    fn check_fluid_cell(product: &str, machine: &str) {
        let data = crate::rules::gamedata::bundled_space_age();
        let recipe = &data.recipes[product];
        let solution = Step {
            recipe: recipe.name.clone(),
            machine: machine.into(),
            crafts_per_s: 0.1,
            machines_exact: 0.2,
            machines: 1,
            inputs: recipe.ingredients.iter().map(|a| (a.name.clone(), a.amount * 0.1)).collect(),
            outputs: IndexMap::from([(product.into(), 0.1)]),
            power_kw: 150.0,
            fuel_per_s: 0.0,
            modules: vec![],
            beacons: 0,
            beacon_modules: vec![],
            speed_mult: 1.0,
            prod: 0.0,
        };
        let acid_rate = solution.inputs["sulfuric-acid"];
        let mut compiler = Compiler {
            data, tech: Arc::new(TechState::everything()), bus: None, plan: Plan::new("p1", product, 0.1),
            tier: Tiers::default(), available: IndexMap::new(), mine: true, modules: "none".into(),
            meters: false, beacons: false, assembler: "assembling-machine-2".into(),
            furnace: "steel-furnace".into(), surface: "vulcanus".into(), recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(), instant_research: false, has_landing_pad: false,
        };
        compiler.recipe(solution, product, true, false, &HashSet::new()).unwrap();
        let [step] = compiler.plan.steps.as_slice() else { panic!("{product}: expected one fluid cell") };
        assert_eq!(step.kind, "chemical_cell");
        assert_eq!(step.inputs["sulfuric-acid"], acid_rate);
        assert_eq!(step.outputs[product], 0.1);
        let cell = step.id.clone();
        compiler.finish_chemistry(product).unwrap();
        let feed = compiler.plan.steps.iter().find(|step| step.kind == "fluid").unwrap();
        assert_eq!(feed.needs, [cell]);
        assert_eq!(feed.params["ports"], json!(["in:sulfuric-acid"]));
        assert!(!crate::execution::fluid_step::local_source("nauvis", "sulfuric-acid", &compiler.data));
    }

    #[test]
    fn blue_science_places_an_oil_well_before_waiting_for_refinery_research() {
        let data = crate::rules::gamedata::bundled_space_age();
        let tech = TechState::from_export(&json!({
            "oil-gathering": {"u": ["pumpjack"]},
            "oil-processing": {"p": ["oil-gathering"], "tr": "mine-entity",
                "u": ["basic-oil-processing", "oil-refinery"]},
            "advanced-oil-processing": {"p": ["oil-processing"], "i": [["chemical-science-pack", 1]],
                "u": ["advanced-oil-processing", "coal-liquefaction"]}
        }), &json!({}));
        let mut compiler = Compiler {
            data, tech: Arc::new(tech), bus: None, plan: Plan::new("p1", "chemical-science-pack", 0.5),
            tier: Tiers::default(), available: IndexMap::new(), mine: true, modules: "none".into(),
            meters: false, beacons: false, assembler: "assembling-machine-2".into(),
            furnace: "stone-furnace".into(), surface: "nauvis".into(),
            recipe_overrides: IndexMap::new(), exclude_recipes: Vec::new(), instant_research: false, has_landing_pad: false,
        };
        compiler.production("chemical-science-pack", 0.5, true).unwrap();
        compiler.finish_chemistry("chemical-science-pack").unwrap();
        let [tank, source, rest @ ..] = compiler.plan.steps.as_slice() else { panic!("missing oil source") };
        assert_eq!(tank.kind, "rail_tank");
        assert_eq!(source.kind, "fluid");
        assert_eq!(source.needs, [tank.id.clone()]);
        assert_eq!(source.research, ["oil-gathering"]);
        assert_eq!(source.params["_power_for_research"], true);
        assert!(!tank.research.iter().any(|tech| tech == "oil-processing"));
        assert!(rest.iter().any(|step| step.kind == "chemical_cell"
            && step.research.iter().any(|tech| tech == "oil-processing")));
    }

    #[test]
    fn space_age_depot_compiles_joint_cargo_and_uses_only_private_lanes() {
        for layout in ["basic", "science"] {
            let data = crate::rules::gamedata::bundled_space_age();
            let supply = prepare_ground_supply(layout, 3600.0, 10, "nauvis", &data).unwrap();
            let mut compiler = Compiler {
                data,
                tech: Arc::new(TechState::everything()),
                bus: None,
                plan: Plan::new("p42", &format!("platform:{layout}"), 0.0),
                tier: Tiers::default(),
                available: IndexMap::new(),
                mine: false,
                modules: "none".into(),
                meters: true,
                beacons: false,
                assembler: "assembling-machine-3".into(),
                furnace: "electric-furnace".into(),
                surface: "nauvis".into(),
                recipe_overrides: IndexMap::new(),
                exclude_recipes: Vec::new(),
                instant_research: false,
                has_landing_pad: false,
            };
            compiler.platform_depot(&supply, layout == "science")
                .unwrap_or_else(|error| panic!("{layout}: {error}"));
            let depot = compiler.plan.steps.iter().find(|s| s.kind == "depot").unwrap();
            assert_eq!(depot.inputs, supply.depot.rates);
            assert_eq!(depot.params["limits"], json!(supply.bill));
            let keys = depot.params["_tap_keys"].as_object().unwrap();
            assert_eq!(keys.len(), supply.depot.rates.len());
            for key in keys.values() {
                let source = compiler.plan.steps.iter().filter(|s| s.params.get("_lane_key") == Some(key)).count();
                assert_eq!(source, 1);
            }
            let steps = &compiler.plan.steps;
            for (i, connection) in steps.iter().enumerate().filter(|(_, s)| s.kind == "chemical_raw" || s.kind == "chemical_manifold") {
                assert!(depot.needs.contains(&connection.id));
                assert!(!connection.needs.is_empty());
                assert!(connection.needs.iter().all(|id|
                    steps[..i].iter().any(|s| s.kind == "chemical_cell" && &s.id == id)));
                assert!(depot.params["_chemical_networks"].get(connection.params["fluid"].as_str().unwrap()).is_some());
            }
            assert!(depot.params.get("_grants").is_none());
            assert_eq!(compiler.plan.steps.iter().filter(|s| s.kind == "landing").count(), usize::from(layout == "science"));
            // Cracking priority: heavy-oil-cracking competes with lubricant -> must carry a pure-vanilla
            // storage-tank + circuit pump gate (`heavy-oil > 15000`); light-oil-cracking has no other
            // light-oil consumer in basic/science -> stays ungated.
            let hcrack = steps.iter().find(|s| s.kind == "chemical_cell" && s.params.get("recipe") == Some(&json!("heavy-oil-cracking"))).unwrap();
            assert_eq!(
                hcrack.params.get("fluid_gate"),
                Some(&json!({"fluid": "heavy-oil", "threshold": DEFAULT_CRACK_GATE_THRESHOLD})),
                "{layout}: heavy-oil-cracking must be tank+pump gated for lubricant priority"
            );
            assert_eq!(hcrack.bom.get(TANK).copied().unwrap_or(0), 1);
            assert_eq!(hcrack.bom.get(PUMP).copied().unwrap_or(0), 1);
            if let Some(lcrack) = steps.iter().find(|s| s.kind == "chemical_cell" && s.params.get("recipe") == Some(&json!("light-oil-cracking"))) {
                assert!(lcrack.params.get("fluid_gate").is_none(), "{layout}: light-oil-cracking should remain ungated without competing light-oil demand");
            }
            // Bus input sharing: intermediates like flying-robot-frame must share shared bus lanes
            // (50/50 splitters) so they never starve downstream asteroid-collector / crusher.
            let frame = steps.iter().find(|s| s.outputs.contains_key("flying-robot-frame")).unwrap();
            assert_eq!(frame.params.get("_share_inputs"), Some(&json!(true)), "{layout}: flying-robot-frame must share inputs");
        }
    }

    #[test]
    fn distant_platform_depot_adds_local_rocket_silos_east_of_depot() {
        let data = crate::rules::gamedata::bundled_space_age();
        let supply = prepare_ground_supply("inner_freighter", 1800.0, 20, "nauvis", &data).unwrap();
        let mut bus = BusState::new(0, 0);
        bus.end_x = 2200;
        for (index, item, supply_rate) in [
            (8, "rocket-fuel", 0.15),
            (10, "low-density-structure", 0.30),
            (12, "processing-unit", 0.20),
        ] {
            bus.lanes.push(crate::geometry::bus_layout::Lane {
                index,
                item: item.into(),
                fc: 150,
                from_west: false,
                supply: supply_rate,
                demand: supply_rate,
                key: None,
                to_end: false,
                quota: false,
            });
        }
        bus.modules.push(crate::geometry::bus_layout::ModuleRec {
            id: "p8:s33-silo".into(),
            name: "silo".into(),
            kind: "silo".into(),
            x: 289,
            y: 0,
            width: 13,
            height: 12,
            entities: vec![crate::geometry::templates::base::Entity::new("rocket-silo", 291, 0, 9, 9, 0)],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        });
        let mut compiler = Compiler {
            data: data.clone(),
            tech: Arc::new(TechState::everything()),
            bus: Some(bus),
            plan: Plan::new("p18", "platform:inner_freighter", 0.0),
            tier: Tiers {
                inserter: "fast-inserter".into(),
                ..Tiers::default()
            },
            available: IndexMap::new(),
            mine: false,
            modules: "none".into(),
            meters: true,
            beacons: false,
            assembler: "assembling-machine-2".into(),
            furnace: "electric-furnace".into(),
            surface: "nauvis".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: false,
        };
        compiler.platform_depot(&supply, false).unwrap();
        let depot_pos = compiler.plan.steps.iter().position(|s| s.kind == "depot").unwrap();
        let depot_id = compiler.plan.steps[depot_pos].id.clone();
        assert_eq!(compiler.plan.steps[depot_pos].params["robots"], json!(20));
        let silos: Vec<(usize, &PlanStep)> = compiler
            .plan
            .steps
            .iter()
            .enumerate()
            .filter(|(_, s)| s.kind == "silo")
            .collect();
        assert_eq!(silos.len(), 1, "distant freighter depot should add 1 local silo inside intake coverage");
        for &(pos, silo) in &silos {
            assert!(pos > depot_pos, "local silo must be placed after depot");
            assert!(silo.needs.contains(&depot_id), "local silo must depend on depot");
            assert_eq!(silo.params.get("_share_inputs"), Some(&json!(true)));
        }
        assert!(
            !compiler.plan.steps.iter().any(|s| s.params.get("recipe").and_then(Json::as_str) == Some("ammoniacal-solution-separation")),
            "Nauvis local rocket-fuel must not pick Aquilo ammoniacal-solution-separation"
        );
        let silo_tap_keys = silos[0]
            .1
            .params
            .get("_tap_keys")
            .and_then(Json::as_object)
            .expect("local silo should bind dedicated _tap_keys for topped-up rocket ingredients");
        for item in ["rocket-fuel", "low-density-structure", "processing-unit"] {
            let expected_key = format!("p18:silo:{item}");
            assert_eq!(
                silo_tap_keys.get(item).and_then(Json::as_str),
                Some(expected_key.as_str()),
                "local silo must tap dedicated lane for {item}"
            );
            let silo_steps: Vec<&PlanStep> = compiler
                .plan
                .steps
                .iter()
                .filter(|s| {
                    s.outputs.contains_key(item)
                        && s.params.get("_lane_key").and_then(Json::as_str) == Some(expected_key.as_str())
                })
                .collect();
            let silo_produced: f64 = silo_steps
                .iter()
                .filter_map(|s| s.outputs.get(item).copied())
                .sum();
            assert!(
                silo_produced >= 0.15 - 1e-6,
                "dedicated {item} silo lane should supply >= 0.15/s (got {silo_produced}, steps={})",
                silo_steps.len()
            );
            let consumed_by_non_silo: f64 = compiler
                .plan
                .steps
                .iter()
                .filter(|s| s.kind != "silo")
                .filter_map(|s| s.inputs.get(item).copied())
                .sum();
            if consumed_by_non_silo > 1e-6 {
                let unkeyed_produced: f64 = compiler
                    .plan
                    .steps
                    .iter()
                    .filter(|s| s.outputs.contains_key(item) && !s.params.contains_key("_lane_key"))
                    .filter_map(|s| s.outputs.get(item).copied())
                    .sum();
                assert!(
                    unkeyed_produced >= consumed_by_non_silo - 1e-6,
                    "non-silo {item} consumers need unkeyed supply >= {consumed_by_non_silo} (got {unkeyed_produced})"
                );
            }
        }
        let last_sf_pos = compiler
            .plan
            .steps
            .iter()
            .rposition(|s| s.outputs.contains_key("solid-fuel"))
            .expect("rocket-fuel top-up must schedule solid-fuel producers");
        let first_rf_pos = compiler
            .plan
            .steps
            .iter()
            .position(|s| s.outputs.contains_key("rocket-fuel"))
            .expect("rocket-fuel top-up must schedule rocket-fuel producers");
        assert!(
            last_sf_pos < first_rf_pos,
            "all solid-fuel producers (last={last_sf_pos}) must be scheduled before rocket-fuel consumers (first={first_rf_pos})"
        );
        for consumable in ["firearm-magazine", "repair-pack"] {
            let producer = compiler
                .plan
                .steps
                .iter()
                .find(|s| s.outputs.contains_key(consumable))
                .unwrap_or_else(|| panic!("expected producer for {consumable}"));
            assert!(
                !producer.params.contains_key("_quota"),
                "recurring ship consumable {consumable} must not carry a one-shot lifetime _quota"
            );
            assert_eq!(
                producer.params.get("_no_meter"),
                Some(&json!(true)),
                "recurring ship consumable {consumable} should rely on chest cap instead of lifetime meter"
            );
        }
        let gun_producer = compiler
            .plan
            .steps
            .iter()
            .find(|s| s.outputs.contains_key("gun-turret"))
            .expect("expected gun-turret producer");
        assert!(
            gun_producer.params.contains_key("_quota"),
            "non-consumable hull equipment should keep one-shot _quota metering"
        );
        crate::execution::chemical_network::check_platform_networks(&compiler.plan, &data)
            .expect("distant platform depot with local silos must close all chemical networks");
    }

    #[test]
    fn aquilo_cruiser_adds_local_silo_even_when_prior_silo_is_at_bus_tail() {
        let data = crate::rules::gamedata::bundled_space_age();
        let supply = prepare_ground_supply("aquilo_cruiser", 1800.0, 20, "nauvis", &data).unwrap();
        let mut bus = BusState::new(0, 0);
        bus.end_x = 3280;
        for (index, item, supply_rate) in [
            (8, "rocket-fuel", 0.15),
            (10, "low-density-structure", 0.30),
            (12, "processing-unit", 0.20),
        ] {
            bus.lanes.push(crate::geometry::bus_layout::Lane {
                index,
                item: item.into(),
                fc: 150,
                from_west: false,
                supply: supply_rate,
                demand: supply_rate,
                key: None,
                to_end: false,
                quota: false,
            });
        }
        bus.modules.push(crate::geometry::bus_layout::ModuleRec {
            id: "p18:s87-silo".into(),
            name: "silo".into(),
            kind: "silo".into(),
            x: 3267,
            y: 0,
            width: 13,
            height: 12,
            entities: vec![crate::geometry::templates::base::Entity::new("rocket-silo", 3269, 2, 9, 9, 0)],
            ports: vec![],
            external: vec![],
            warnings: vec![],
            info: Default::default(),
        });
        let mut compiler = Compiler {
            data: data.clone(),
            tech: Arc::new(TechState::everything()),
            bus: Some(bus),
            plan: Plan::new("p21", "platform:aquilo_cruiser", 0.0),
            tier: Tiers {
                inserter: "fast-inserter".into(),
                ..Tiers::default()
            },
            available: IndexMap::from([("carbon-fiber".into(), 1.0)]),
            mine: true,
            modules: "none".into(),
            meters: true,
            beacons: false,
            assembler: "assembling-machine-2".into(),
            furnace: "electric-furnace".into(),
            surface: "nauvis".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: true,
        };
        compiler.platform_depot(&supply, false).unwrap();
        let depot_pos = compiler.plan.steps.iter().position(|s| s.kind == "depot").unwrap();
        let depot_id = compiler.plan.steps[depot_pos].id.clone();
        let silos: Vec<(usize, &PlanStep)> = compiler
            .plan
            .steps
            .iter()
            .enumerate()
            .filter(|(_, s)| s.kind == "silo")
            .collect();
        assert_eq!(silos.len(), 1, "aquilo_cruiser depot must append 1 local silo when projected >800 tiles east");
        assert!(silos[0].0 > depot_pos);
        assert!(silos[0].1.needs.contains(&depot_id));
        assert_eq!(silos[0].1.params.get("roboport"), Some(&json!(true)));
        assert!(silos[0].1.rate >= 0.25 - 1e-6, "local cruiser silo should run >= 0.25/s (got {})", silos[0].1.rate);
        crate::execution::chemical_network::check_platform_networks(&compiler.plan, &data)
            .expect("aquilo_cruiser depot with local silo must close all chemical networks");
    }

    #[test]
    fn oil_cracking_gate_activates_only_when_fluid_has_competing_consumers() {
        let data = crate::rules::gamedata::bundled_space_age();
        // 1) Pure plastic-bar (no lubricant, no solid-fuel-from-light-oil): neither cracker is gated.
        let mut plastic = Compiler {
            data: data.clone(),
            tech: Arc::new(TechState::everything()),
            bus: None,
            plan: Plan::new("p-plastic", "plastic-bar", 1.0),
            tier: Tiers::default(),
            available: IndexMap::new(),
            mine: false,
            modules: "none".into(),
            meters: true,
            beacons: false,
            assembler: "assembling-machine-3".into(),
            furnace: "electric-furnace".into(),
            surface: "nauvis".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: false,
        };
        plastic.production("plastic-bar", 1.0, true).unwrap();
        let hcrack = plastic.plan.steps.iter()
            .find(|s| s.kind == "chemical_cell" && s.params.get("recipe") == Some(&json!("heavy-oil-cracking")))
            .expect("plastic-bar should include heavy-oil-cracking");
        assert!(hcrack.params.get("fluid_gate").is_none());

        // 2) Joint cargo needing lubricant + rocket-fuel + plastic-bar: BOTH heavy and light cracking gated!
        let supply = prepare_ground_supply("inner_freighter", 3600.0, 10, "nauvis", &data).unwrap();
        let mut freighter = Compiler {
            data,
            tech: Arc::new(TechState::everything()),
            bus: None,
            plan: Plan::new("p-freighter", "platform:inner_freighter", 0.0),
            tier: Tiers {
                inserter: "fast-inserter".into(),
                ..Tiers::default()
            },
            available: IndexMap::new(),
            mine: false,
            modules: "none".into(),
            meters: true,
            beacons: false,
            assembler: "assembling-machine-3".into(),
            furnace: "electric-furnace".into(),
            surface: "nauvis".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: false,
        };
        freighter.platform_depot(&supply, false).unwrap();
        let fh = freighter.plan.steps.iter()
            .find(|s| s.kind == "chemical_cell" && s.params.get("recipe") == Some(&json!("heavy-oil-cracking")))
            .expect("inner_freighter should include heavy-oil-cracking");
        assert_eq!(
            fh.params.get("fluid_gate"),
            Some(&json!({"fluid": "heavy-oil", "threshold": DEFAULT_CRACK_GATE_THRESHOLD}))
        );
        if let Some(fl) = freighter.plan.steps.iter()
            .find(|s| s.kind == "chemical_cell" && s.params.get("recipe") == Some(&json!("light-oil-cracking")))
        {
            let has_light_other = freighter.plan.steps.iter().any(|s| {
                s.params.get("recipe") != Some(&json!("light-oil-cracking"))
                    && s.inputs.get("light-oil").is_some_and(|&r| r > 1e-9)
            });
            if has_light_other {
                assert_eq!(
                    fl.params.get("fluid_gate"),
                    Some(&json!({"fluid": "light-oil", "threshold": DEFAULT_CRACK_GATE_THRESHOLD}))
                );
            }
        }
    }

    #[test]
    fn rocket_parts_compile_to_silos_and_stay_off_bus() {
        let data = crate::rules::gamedata::bundled_space_age();
        let recipe = &data.recipes["rocket-part"];
        let available = recipe.ingredients.iter().map(|a| (a.name.clone(), 100.0)).collect();
        let mut compiler = Compiler {
            data,
            tech: Arc::new(TechState::everything()),
            bus: None,
            plan: Plan::new("p1", "rocket-part", 1.5),
            tier: Tiers::default(),
            available,
            mine: false,
            modules: "none".into(),
            meters: false,
            beacons: false,
            assembler: "assembling-machine-3".into(),
            furnace: "electric-furnace".into(),
            surface: "nauvis".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: false,
        };
        compiler.production("rocket-part", 1.5, true).unwrap();
        let steps = &compiler.plan.steps;
        assert!(steps.len() > 1);
        assert!((steps.iter().map(|s| s.rate).sum::<f64>() - 1.5).abs() < 1e-6);
        assert!(steps.iter().all(|s| s.kind == "silo"
            && s.inputs.len() == 3 && s.outputs.is_empty()
            && !s.params.contains_key("_to_end")
            && s.power_kw >= 3990.0));
        assert_eq!(compiler.plan.bom["rocket-silo"], steps.len() as i64);
    }
}

#[cfg(test)]
mod research_bottleneck_guard_tests {
    use super::*;

    fn blue_starved_report() -> ResearchBottleneckReport {
        let raw = json!({
            "surface": "nauvis",
            "research": "electric-engine",
            "progress": 0.54,
            "labs": 55,
            "compatible_labs": 55,
            "unpowered_labs": 0,
            "missing_pack_labs": 55,
            "bottleneck": "chemical-science-pack",
            "packs": {
                "automation-science-pack": {
                    "amount": 1, "made_per_s": 2.4, "used_per_s": 0.15,
                    "need_per_s": 1.1, "shortfall_per_s": 0.0, "missing_labs": 0
                },
                "logistic-science-pack": {
                    "amount": 1, "made_per_s": 1.8, "used_per_s": 0.15,
                    "need_per_s": 1.1, "shortfall_per_s": 0.0, "missing_labs": 0
                },
                "chemical-science-pack": {
                    "amount": 1, "made_per_s": 0.15, "used_per_s": 0.15,
                    "need_per_s": 1.1, "shortfall_per_s": 0.95, "missing_labs": 55
                }
            }
        });
        analyze_research_bottleneck(&raw, &TechState::default(), "nauvis")
    }

    fn blue_research_with_partial_lab_blocks(blue_fed_starved: bool, with_records: bool) -> Json {
        let mut positions = Vec::new();
        let mut blocks = Vec::new();
        let mut blue_missing = 0;
        for (block, base_x, packs) in [
            ("red-green-only", 10i64, vec!["automation-science-pack", "logistic-science-pack"]),
            (
                "red-green-blue",
                100i64,
                vec!["automation-science-pack", "logistic-science-pack", "chemical-science-pack"],
            ),
        ] {
            for i in 0..5 {
                let x = base_x + i * 4;
                let y = 20;
                let fed_blue = packs.contains(&"chemical-science-pack");
                let missing_blue = !fed_blue || blue_fed_starved;
                if missing_blue {
                    blue_missing += 1;
                }
                positions.push(json!({
                    "x": x, "y": y,
                    "compatible": true,
                    "powered": true,
                    "active": true,
                    "units": 0.1,
                    "missing": if missing_blue { json!(["chemical-science-pack"]) } else { json!([]) }
                }));
                if with_records {
                    blocks.push(json!({"x": x, "y": y, "packs": packs.clone(), "_block": block}));
                }
            }
        }
        for block in &mut blocks {
            if let Some(obj) = block.as_object_mut() {
                obj.remove("_block");
            }
        }
        let mut raw = json!({
            "surface": "nauvis",
            "research": "electric-engine",
            "progress": 0.5,
            "labs": 10,
            "compatible_labs": 10,
            "unpowered_labs": 0,
            "missing_pack_labs": blue_missing,
            "packs": {
                "automation-science-pack": {
                    "amount": 1, "made_per_s": 2.0, "used_per_s": 1.0,
                    "need_per_s": 1.0, "shortfall_per_s": 0.0, "missing_labs": 0
                },
                "logistic-science-pack": {
                    "amount": 1, "made_per_s": 2.0, "used_per_s": 1.0,
                    "need_per_s": 1.0, "shortfall_per_s": 0.0, "missing_labs": 0
                },
                "chemical-science-pack": {
                    "amount": 1, "made_per_s": if blue_fed_starved { 0.1 } else { 0.6 },
                    "used_per_s": 0.1, "need_per_s": 1.0,
                    "shortfall_per_s": 0.9, "missing_labs": blue_missing
                }
            },
            "lab_positions": positions
        });
        if with_records {
            raw["lab_blocks"] = json!(blocks);
        }
        raw
    }

    #[test]
    fn blue_research_ignores_labs_whose_block_is_not_fed_blue() {
        let raw = blue_research_with_partial_lab_blocks(false, true);
        let report = analyze_research_bottleneck(&raw, &TechState::default(), "nauvis");
        assert_eq!(report.bottleneck_pack, None);
        assert_eq!(report.packs["chemical-science-pack"].missing_labs, 0);
        assert!((report.packs["chemical-science-pack"].need_per_s - 0.5).abs() < 1e-6);
        assert_eq!(report.unfed_labs, 5);
        assert_eq!(report.unfed_labs_by_missing_pack["chemical-science-pack"], 5);
        assert_eq!(report.status, "healthy");
        assert!(
            report.summary.contains("5 台实验室运行中") && !report.summary.contains("10 台实验室运行中"),
            "{}",
            report.summary
        );
        assert_eq!(report.to_json()["unfed_labs"], 5);
    }

    #[test]
    fn blue_research_counts_only_blue_fed_labs_when_they_starve() {
        let raw = blue_research_with_partial_lab_blocks(true, true);
        let report = analyze_research_bottleneck(&raw, &TechState::default(), "nauvis");
        assert_eq!(report.bottleneck_pack.as_deref(), Some("chemical-science-pack"));
        assert_eq!(report.packs["chemical-science-pack"].missing_labs, 5);
        assert!((report.packs["chemical-science-pack"].need_per_s - 0.5).abs() < 1e-6);
        assert_eq!(report.missing_pack_labs, 5);
        assert_eq!(report.unfed_labs, 5);
        assert!(
            matches!(
                evaluate_research_lab_guard(&report, "electric-engine", true, 2, false, false, 0.0, false),
                ScienceGuardDecision::Reject(_)
            ),
            "a real blue shortage in blue-fed labs must still block new labs"
        );
    }

    #[test]
    fn labs_without_block_records_keep_present_counting() {
        let raw = blue_research_with_partial_lab_blocks(false, false);
        let report = analyze_research_bottleneck(&raw, &TechState::default(), "nauvis");
        assert_eq!(report.bottleneck_pack.as_deref(), Some("chemical-science-pack"));
        assert_eq!(report.packs["chemical-science-pack"].missing_labs, 5);
        assert!((report.packs["chemical-science-pack"].need_per_s - 1.0).abs() < 1e-6);
        assert_eq!(report.unfed_labs, 0);
        assert!(report.unfed_labs_by_missing_pack.is_empty());
    }

    #[test]
    fn lab_block_feeds_map_store_modules_to_lab_center_tiles() {
        use crate::geometry::templates::base::Entity;
        use std::sync::{Arc, RwLock};

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fai-lab-block-feeds-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::world::WorldStore::new(&dir, "nauvis");
        let lab = serde_json::to_value(Entity::new("lab", 10, 20, 3, 3, 0)).unwrap();
        let bus = json!({
            "x0": 0, "B": 0, "end_x": 40,
            "modules": [{
                "id": "m1", "name": "lab_chain", "kind": "lab_chain",
                "x": 0, "y": 0, "width": 40, "height": 30,
                "entities": [lab], "ports": [],
                "info": {"kind": "lab_chain", "packs": ["automation-science-pack", "logistic-science-pack"]}
            }]
        });
        let mut tx = crate::world::WorldTransaction::new("seed-lab-module");
        tx.district_data_updates
            .insert("bus-main".into(), json!({"bus_state": bus}));
        store.commit(&tx, Some("nauvis")).unwrap();
        let settings = Arc::new(RwLock::new(crate::core::Settings {
            surface: "nauvis".into(),
            state_file: dir.join("world_state.json"),
            ..Default::default()
        }));
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            Arc::new(PlanningGuardMockBridge { research_supply: json!({}) }),
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::default()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some("bus-main".into()),
            None,
        );
        let feeds = lab_block_feeds(&ctx, "nauvis");
        assert_eq!(
            feeds,
            vec![(
                11,
                21,
                vec![
                    "automation-science-pack".to_string(),
                    "logistic-science-pack".to_string()
                ]
            )]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn blue_research_without_any_blue_fed_lab(made_blue: f64) -> Json {
        let mut raw = blue_research_with_partial_lab_blocks(false, true);
        let positions: Vec<Json> = raw["lab_positions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|detail| detail["x"].as_i64().is_some_and(|x| x < 100))
            .cloned()
            .collect();
        let blocks: Vec<Json> = raw["lab_blocks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| block["x"].as_i64().is_some_and(|x| x < 100))
            .cloned()
            .collect();
        assert_eq!(positions.len(), 5);
        raw["lab_positions"] = json!(positions);
        raw["lab_blocks"] = json!(blocks);
        raw["labs"] = json!(5);
        raw["compatible_labs"] = json!(5);
        raw["missing_pack_labs"] = json!(5);
        raw["packs"]["chemical-science-pack"]["missing_labs"] = json!(5);
        raw["packs"]["chemical-science-pack"]["need_per_s"] = json!(0.5);
        raw["packs"]["chemical-science-pack"]["made_per_s"] = json!(made_blue);
        raw
    }

    #[test]
    fn all_powered_labs_without_blue_route_reports_no_fed_labs() {
        let raw = blue_research_without_any_blue_fed_lab(0.6);
        let report = analyze_research_bottleneck(&raw, &TechState::default(), "nauvis");
        assert_eq!(report.status, "no_fed_labs");
        assert_eq!(report.bottleneck_pack.as_deref(), Some("chemical-science-pack"));
        assert_eq!(report.unfed_labs, 5);
        assert!(
            report.summary.contains("chemical-science-pack") && report.summary.contains('5'),
            "{}",
            report.summary
        );
        assert!(!report.summary.contains("供给正常"), "{}", report.summary);
        assert_eq!(
            evaluate_research_lab_guard(
                &report,
                "electric-engine",
                true,
                2,
                false,
                true,
                0.0,
                false
            ),
            ScienceGuardDecision::Allow,
            "a new blue-fed lab block must be allowed when blue is produced"
        );
    }

    #[test]
    fn no_fed_labs_guard_blocks_when_pack_is_not_produced_unless_plan_builds_it() {
        let raw = blue_research_without_any_blue_fed_lab(0.0);
        let report = analyze_research_bottleneck(&raw, &TechState::default(), "nauvis");
        assert_eq!(report.status, "no_fed_labs");
        assert!(matches!(
            evaluate_research_lab_guard(&report, "electric-engine", true, 6, false, false, 0.0, false),
            ScienceGuardDecision::Reject(_)
        ));
        assert!(matches!(
            evaluate_research_lab_guard(&report, "electric-engine", true, 6, false, false, 0.0, true),
            ScienceGuardDecision::Warn(_)
        ));
        assert_eq!(
            evaluate_research_lab_guard(&report, "electric-engine", true, 6, true, false, 0.0, false),
            ScienceGuardDecision::Allow
        );
    }

    #[test]
    fn red_green_labs_are_not_counted_as_missing_blue() {
        let raw = json!({
            "surface": "nauvis",
            "research": "automation-2",
            "progress": 0.3,
            "labs": 12,
            "compatible_labs": 12,
            "unpowered_labs": 0,
            "missing_pack_labs": 0,
            "packs": {
                "automation-science-pack": {
                    "amount": 1, "made_per_s": 1.0, "used_per_s": 0.5,
                    "need_per_s": 0.5, "shortfall_per_s": 0.0, "missing_labs": 0
                },
                "logistic-science-pack": {
                    "amount": 1, "made_per_s": 1.0, "used_per_s": 0.5,
                    "need_per_s": 0.5, "shortfall_per_s": 0.0, "missing_labs": 0
                }
            }
        });
        let tech = TechState::from_export(
            &json!({
                "automation-2": {
                    "i": [["automation-science-pack", 1], ["logistic-science-pack", 1]],
                    "n": 100, "s": 15.0, "u": []
                }
            }),
            &json!({}),
        );
        let report = analyze_research_bottleneck(&raw, &tech, "nauvis");
        assert_eq!(
            report.required_packs,
            vec!["automation-science-pack".to_string(), "logistic-science-pack".to_string()]
        );
        assert!(!report.packs.contains_key("chemical-science-pack"));
        assert_eq!(report.missing_pack_labs, 0);
        assert_eq!(report.idle_labs_by_missing_pack.len(), 0);
        assert_eq!(report.bottleneck_pack, None);
        assert_eq!(report.status, "healthy");
    }

    #[test]
    fn research_lab_guard_ignores_active_blue_bottleneck_for_red_green_target() {
        let report = blue_starved_report();
        assert_eq!(report.bottleneck_pack.as_deref(), Some("chemical-science-pack"));
        let decision = evaluate_research_lab_guard(
            &report,
            "steel-processing",
            false,
            6,
            false,
            false,
            0.0,
            false,
        );
        assert_eq!(decision, ScienceGuardDecision::Allow);
    }

    #[test]
    fn production_guard_rejects_surplus_pack_and_allows_bottleneck_or_force() {
        let report = blue_starved_report();
        assert_eq!(report.bottleneck_pack.as_deref(), Some("chemical-science-pack"));
        assert!((report.deficit_per_s - 0.95).abs() < 1e-6);

        // Expanding surplus red science while 55 labs starve on blue -> reject.
        match evaluate_science_production_guard(&report, "automation-science-pack", 0, false) {
            ScienceGuardDecision::Reject(msg) => {
                assert!(msg.contains("chemical-science-pack"), "{msg}");
                assert!(msg.contains("0.95"), "{msg}");
                assert!(msg.contains("spec.force=true"), "{msg}");
            }
            other => panic!("expected Reject, got {other:?}"),
        }

        // Expanding the bottleneck pack itself -> allow.
        assert_eq!(
            evaluate_science_production_guard(&report, "chemical-science-pack", 4, false),
            ScienceGuardDecision::Allow
        );

        // Explicit force=true -> downgraded to Warn.
        assert!(matches!(
            evaluate_science_production_guard(&report, "logistic-science-pack", 0, true),
            ScienceGuardDecision::Warn(_)
        ));

        // Pre-building an unrelated future pack without labs -> allow.
        assert_eq!(
            evaluate_science_production_guard(&report, "military-science-pack", 0, false),
            ScienceGuardDecision::Allow
        );

        // Adding labs onto an unrelated pack during severe starvation -> reject unless forced.
        assert!(matches!(
            evaluate_science_production_guard(&report, "military-science-pack", 8, false),
            ScienceGuardDecision::Reject(_)
        ));
    }

    #[test]
    fn research_guard_blocks_idle_lab_spam_but_preserves_stage_scenarios() {
        let report = blue_starved_report();

        // Adding 10 more labs without producing blue science during 55-lab blue starvation -> reject.
        match evaluate_research_lab_guard(&report, "electric-engine", true, 10, false, false, 0.0, false) {
            ScienceGuardDecision::Reject(msg) => {
                assert!(msg.contains("chemical-science-pack"), "{msg}");
                assert!(msg.contains("55/55"), "{msg}");
                assert!(msg.contains("spec.force=true"), "{msg}");
            }
            other => panic!("expected Reject, got {other:?}"),
        }

        // Building a new blue-science research district (s1-blue-science / s1-nauvis-blue-district)
        // produces the bottleneck pack -> allow!
        assert_eq!(
            evaluate_research_lab_guard(&report, "advanced-oil-processing", true, 2, true, false, 0.0, false),
            ScienceGuardDecision::Allow
        );

        // Explicit force=true -> Warn instead of Reject.
        assert!(matches!(
            evaluate_research_lab_guard(&report, "electric-engine", true, 10, false, false, 0.0, true),
            ScienceGuardDecision::Warn(_)
        ));

        // Early bootstrap with only 2 active labs -> Warn, never hard reject.
        let early = analyze_research_bottleneck(
            &json!({
                "surface": "nauvis", "research": "automation-2", "progress": 0.1,
                "labs": 2, "compatible_labs": 2, "unpowered_labs": 0, "missing_pack_labs": 2,
                "packs": {
                    "automation-science-pack": {"amount": 1, "made_per_s": 0.5, "used_per_s": 0.0, "need_per_s": 0.1, "shortfall_per_s": 0.0, "missing_labs": 0},
                    "logistic-science-pack": {"amount": 1, "made_per_s": 0.0, "used_per_s": 0.0, "need_per_s": 0.1, "shortfall_per_s": 0.1, "missing_labs": 2}
                }
            }),
            &TechState::default(),
            "nauvis",
        );
        assert!(matches!(
            evaluate_research_lab_guard(&early, "automation-2", true, 2, false, false, 0.0, false),
            ScienceGuardDecision::Warn(_)
        ));

        // nauvis-gleba-research: off-planet space-science-pack lands at bus-nauvis-orbit while
        // old ground labs miss space-science-pack -> building labs at the landing pad bus is allowed!
        let orbital = analyze_research_bottleneck(
            &json!({
                "surface": "nauvis", "research": "space-platform-thruster", "progress": 0.0,
                "labs": 12, "compatible_labs": 12, "unpowered_labs": 0, "missing_pack_labs": 12,
                "packs": {
                    "automation-science-pack": {"amount": 1, "made_per_s": 1.0, "used_per_s": 0.0, "need_per_s": 0.4, "shortfall_per_s": 0.0, "missing_labs": 0},
                    "space-science-pack": {"amount": 1, "made_per_s": 0.0, "used_per_s": 0.0, "need_per_s": 0.4, "shortfall_per_s": 0.4, "missing_labs": 12}
                }
            }),
            &TechState::default(),
            "nauvis",
        );
        assert_eq!(
            evaluate_research_lab_guard(&orbital, "space-platform-thruster", true, 8, false, true, 0.0, false),
            ScienceGuardDecision::Allow
        );

        // Freshly built unconsumed green-science lane (0.4/s spare on local bus) backed up so
        // live made_per_s dropped to 0.17/s -> labs reusing that lane must be allowed, while
        // a plan without spare bus capacity is still rejected.
        let idle_green = analyze_research_bottleneck(
            &json!({
                "surface": "nauvis", "research": "logistics-2", "progress": 0.0,
                "labs": 6, "compatible_labs": 6, "unpowered_labs": 0, "missing_pack_labs": 6,
                "packs": {
                    "automation-science-pack": {"amount": 1, "made_per_s": 0.5, "used_per_s": 0.0, "need_per_s": 0.4, "shortfall_per_s": 0.0, "missing_labs": 0},
                    "logistic-science-pack": {"amount": 1, "made_per_s": 0.17, "used_per_s": 0.0, "need_per_s": 0.4, "shortfall_per_s": 0.23, "missing_labs": 6}
                }
            }),
            &TechState::default(),
            "nauvis",
        );
        assert_eq!(
            evaluate_research_lab_guard(&idle_green, "logistics-2", true, 6, false, true, 0.4, false),
            ScienceGuardDecision::Allow
        );
        assert!(matches!(
            evaluate_research_lab_guard(&idle_green, "logistics-2", true, 6, false, false, 0.0, false),
            ScienceGuardDecision::Reject(_)
        ));
    }

    #[test]
    fn delivery_blocked_bottleneck_still_blocks_surplus_pack_expansion() {
        let delivery = analyze_research_bottleneck(
            &json!({
                "surface": "nauvis", "research": "advanced-oil-processing", "progress": 0.25,
                "labs": 10, "compatible_labs": 10, "unpowered_labs": 0, "missing_pack_labs": 8,
                "packs": {
                    "automation-science-pack": {"amount": 1, "made_per_s": 1.5, "used_per_s": 0.1, "need_per_s": 0.4, "shortfall_per_s": 0.0, "missing_labs": 0},
                    "chemical-science-pack": {"amount": 1, "made_per_s": 0.8, "used_per_s": 0.1, "need_per_s": 0.4, "shortfall_per_s": 0.0, "missing_labs": 8}
                }
            }),
            &TechState::default(),
            "nauvis",
        );
        assert_eq!(delivery.status, "delivery_blocked");
        assert_eq!(delivery.deficit_per_s, 0.0);
        match evaluate_science_production_guard(&delivery, "automation-science-pack", 0, false) {
            ScienceGuardDecision::Reject(msg) => {
                assert!(msg.contains("chemical-science-pack"), "{msg}");
                assert!(msg.contains("supply_ports"), "{msg}");
            }
            other => panic!("expected Reject, got {other:?}"),
        }
    }

    struct PlanningGuardMockBridge {
        research_supply: Json,
    }

    impl crate::core::Bridge for PlanningGuardMockBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 3600})),
                "set_config" | "export_prototypes" => Ok(json!({})),
                "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": false})),
                "power_budget" => Ok(json!({"use_w": 1e6, "generators": {"steam-engine": 20}, "surface_solar_mult": 1.0})),
                "research_supply" => Ok(self.research_supply.clone()),
                "research_status" => Ok(json!({"current": "electric-engine", "progress": 0.54})),
                "enemy_mode" => Ok(json!({"no_enemies": false})),
                "scan_area" => {
                    let ((x0, y0), (x1, y1)): ((i64, i64), (i64, i64)) =
                        serde_json::from_value(args["area"].clone())?;
                    let rows = vec![".".repeat((x1 - x0) as usize); (y1 - y0) as usize];
                    Ok(json!({"x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows}))
                }
                other => Err(Error::Command(format!("unexpected planning guard mock call: {other}"))),
            }
        }
    }

    #[test]
    fn explicit_factory_district_keeps_local_surplus() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-plan-district-{}-{stamp}", std::process::id()));
        let settings = Arc::new(std::sync::RwLock::new(crate::core::Settings {
            state_file: dir.join("world_state.json"),
            ..Default::default()
        }));
        let data = crate::rules::gamedata::bundled_space_age();
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(), Arc::new(PlanningGuardMockBridge { research_supply: json!({}) }),
            Some(data.clone()), Some(TechState::everything()),
        ));
        perception.ensure_live().unwrap();
        perception.set_data(data);
        perception.set_tech(TechState::everything());
        let ctx = LogisticsContext::new(
            settings, perception, Some(crate::world::WorldStore::new(&dir, "nauvis")), None, None,
        );
        let orbit = IndexMap::from([("iron-plate".into(), 3.0), ("copper-plate".into(), 3.0)]);
        let late = IndexMap::from([("iron-plate".into(), 3.0)]);
        for (id, origin, lanes) in [("bus-orbit", (0, 0), &orbit), ("bus-late", (800, 0), &late)] {
            let items: Vec<String> = lanes.keys().cloned().collect();
            if id == "bus-late" {
                // The original site occupies the first district's east reserve.
                let err = district::init(&ctx.with_district(id), Some((400, 0)), &items, lanes, None).unwrap_err();
                assert!(err.to_string().contains("向东扩到"), "{err}");
            }
            district::init(&ctx.with_district(id), Some(origin), &items, lanes, None).unwrap();
        }
        assert_eq!(ctx.active_district_id(), "bus-late");
        assert_eq!(district::select(&ctx, "iron-gear-wheel", &[], true), "bus-orbit");

        let mut spec = json!({"product":"iron-gear-wheel", "rate":1.0, "mine":false,
            "reuse":true, "measure":false, "district":"missing"});
        let error = plan(&ctx, "production", &spec).unwrap_err();
        assert!(error.to_string().contains("bus-missing"));
        assert!(ctx.store.as_ref().unwrap().plans(Some("nauvis")).unwrap().is_empty());

        spec["district"] = json!("late");
        let built_plan = plan(&ctx, "production", &spec).unwrap();
        assert_eq!(built_plan["district"], "bus-late");
        let plans = ctx.store.as_ref().unwrap().plans(Some("nauvis")).unwrap();
        let steps = &plans[built_plan["id"].as_str().unwrap()].plan.steps;
        assert!(steps.iter().any(|step| step.inputs.contains_key("iron-plate")));
        assert!(steps.iter().all(|step| !step.outputs.contains_key("iron-plate")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn plan_factory_end_to_end_enforces_science_bottleneck_guard_and_force_override() {
        use std::sync::RwLock;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-plan-guard-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = crate::core::Settings::default();
        settings.state_file = dir.join("world_state.json");
        let bridge: Arc<dyn crate::core::Bridge> = Arc::new(PlanningGuardMockBridge {
            research_supply: json!({
                "surface": "nauvis",
                "research": "electric-engine",
                "progress": 0.54,
                "labs": 55,
                "compatible_labs": 55,
                "unpowered_labs": 0,
                "missing_pack_labs": 55,
                "bottleneck": "chemical-science-pack",
                "packs": {
                    "automation-science-pack": {"amount": 1, "made_per_s": 2.4, "used_per_s": 0.12, "need_per_s": 1.1, "shortfall_per_s": 0.0, "missing_labs": 0},
                    "logistic-science-pack": {"amount": 1, "made_per_s": 1.8, "used_per_s": 0.12, "need_per_s": 1.1, "shortfall_per_s": 0.0, "missing_labs": 0},
                    "chemical-science-pack": {"amount": 1, "made_per_s": 0.12, "used_per_s": 0.12, "need_per_s": 1.1, "shortfall_per_s": 0.98, "missing_labs": 55}
                }
            }),
        });
        let store = crate::world::WorldStore::new(&dir, "nauvis");
        let tech = TechState::from_export(
            &json!({
                "steel-processing": {"i": [["automation-science-pack", 1]], "n": 50, "s": 15.0, "u": ["steel-plate"]},
                "electric-engine": {"i": [["automation-science-pack", 1], ["logistic-science-pack", 1], ["chemical-science-pack", 1]], "n": 75, "s": 30.0, "u": ["electric-engine-unit"]}
            }),
            &json!({
                "automation-science-pack": {"e": true},
                "chemical-science-pack": {"e": true},
                "iron-plate": {"e": true},
                "copper-plate": {"e": true},
                "iron-gear-wheel": {"e": true},
                "assembling-machine-2": {"e": true},
                "stone-furnace": {"e": true},
                "transport-belt": {"e": true},
                "inserter": {"e": true},
                "small-electric-pole": {"e": true},
                "lab": {"e": true}
            }),
        );
        let settings = Arc::new(RwLock::new(settings));
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(tech.clone()),
        ));
        perception.ensure_live().unwrap();
        perception.set_data(crate::rules::gamedata::bundled_space_age());
        perception.set_tech(tech);
        let ctx = LogisticsContext::new(settings, perception, Some(store), None, None);

        // 1. Expanding surplus red science is rejected and leaves no persisted plan.
        let blocked = plan(
            &ctx,
            "production",
            &json!({"product": "automation-science-pack", "rate": 1.0, "mine": false, "reuse": false, "measure": false}),
        );
        let err = blocked.unwrap_err().to_string();
        assert!(err.contains("chemical-science-pack"), "{err}");
        assert!(err.contains("0.98"), "{err}");
        assert!(ctx.store.as_ref().unwrap().plans(Some("nauvis")).unwrap().is_empty());

        // 2. Adding labs for a red-only tech is allowed: the plan queues that tech first,
        //    so its labs only need red packs and the active blue shortage does not apply.
        let allowed_labs = plan(
            &ctx,
            "research",
            &json!({"tech": "steel-processing", "labs": 6, "mine": false, "reuse": false, "measure": false, "import": false}),
        )
        .expect("red-only research labs must not be blocked by the active blue shortage");
        assert!(allowed_labs["id"].as_str().is_some(), "{allowed_labs}");
        let saved_labs = ctx.store.as_ref().unwrap().plans(Some("nauvis")).unwrap();
        let lab_steps = &saved_labs[allowed_labs["id"].as_str().unwrap()].plan.steps;
        let queue_pos = lab_steps.iter().position(|s| s.id == "queue-research").unwrap();
        let lab_pos = lab_steps.iter().position(|s| s.kind == "lab_chain").unwrap();
        assert_eq!(lab_steps[queue_pos].kind, "research");
        assert_eq!(lab_steps[queue_pos].params["techs"], json!(["steel-processing"]));
        assert!(queue_pos < lab_pos, "queue-research must run before the new lab block");

        // 3. Explicit force=true overrides the guard and records a warning.
        let forced = plan(
            &ctx,
            "production",
            &json!({"product": "automation-science-pack", "rate": 1.0, "mine": false, "reuse": false, "measure": false, "force": true}),
        )
        .unwrap();
        assert!(forced["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("force=true")));

        // 4. Planning the actual bottleneck pack succeeds cleanly without force.
        let blue = plan(
            &ctx,
            "production",
            &json!({"product": "chemical-science-pack", "rate": 0.5, "mine": false, "reuse": false, "measure": false}),
        )
        .unwrap();
        assert_eq!(blue["product"], "chemical-science-pack");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stage12_to_15_research_closure_reclaims_old_labs_and_guards_off_planet_packs() {
        use super::{is_off_planet_science_pack, plan, reclaim_incompatible_lab_supply, research_closure_ingredients};
        use crate::core::{Bridge, Error, Json, Result, Settings};
        use crate::geometry::bus_layout::BusManager;
        use crate::geometry::templates::{landing::{build_landing, LandingSpec}, production};
        use crate::logistics::LogisticsContext;
        use crate::rules::TechState;
        use crate::world::{WorldStore, WorldTransaction};
        use indexmap::IndexMap;
        use std::sync::{Arc, RwLock};

        // 1) research_closure_ingredients pulls military-science-pack from unresearched prereqs
        //    for planet-discovery-aquilo (rocket-turret) and stellar-discovery-solar-system-edge (railgun).
        let tech = TechState::from_export(
            &json!({
                "asteroid-reprocessing": {
                    "i": [
                        ["automation-science-pack", 1], ["logistic-science-pack", 1],
                        ["chemical-science-pack", 1], ["space-science-pack", 1],
                        ["metallurgic-science-pack", 1]
                    ],
                    "n": 1000, "s": 60.0, "p": [], "u": []
                },
                "rocket-turret": {
                    "i": [
                        ["automation-science-pack", 1], ["logistic-science-pack", 1],
                        ["military-science-pack", 1], ["chemical-science-pack", 1],
                        ["space-science-pack", 1], ["agricultural-science-pack", 1]
                    ],
                    "n": 1000, "s": 60.0, "p": [], "u": []
                },
                "planet-discovery-aquilo": {
                    "i": [
                        ["automation-science-pack", 1], ["logistic-science-pack", 1],
                        ["chemical-science-pack", 1], ["production-science-pack", 1],
                        ["utility-science-pack", 1], ["space-science-pack", 1],
                        ["metallurgic-science-pack", 1], ["electromagnetic-science-pack", 1],
                        ["agricultural-science-pack", 1]
                    ],
                    "n": 3000, "s": 60.0, "p": ["rocket-turret"], "u": []
                },
                "railgun": {
                    "i": [
                        ["automation-science-pack", 1], ["logistic-science-pack", 1],
                        ["military-science-pack", 1], ["chemical-science-pack", 1],
                        ["production-science-pack", 1], ["utility-science-pack", 1],
                        ["space-science-pack", 1], ["metallurgic-science-pack", 1],
                        ["electromagnetic-science-pack", 1], ["agricultural-science-pack", 1],
                        ["cryogenic-science-pack", 1]
                    ],
                    "n": 2000, "s": 60.0, "p": [], "u": []
                },
                "stellar-discovery-solar-system-edge": {
                    "i": [
                        ["automation-science-pack", 1], ["logistic-science-pack", 1],
                        ["chemical-science-pack", 1], ["production-science-pack", 1],
                        ["utility-science-pack", 1], ["space-science-pack", 1],
                        ["metallurgic-science-pack", 1], ["electromagnetic-science-pack", 1],
                        ["agricultural-science-pack", 1], ["cryogenic-science-pack", 1]
                    ],
                    "n": 5000, "s": 60.0, "p": ["railgun"], "u": []
                }
            }),
            &json!({
                "automation-science-pack": {"e": true},
                "logistic-science-pack": {"e": true},
                "chemical-science-pack": {"e": true},
                "iron-plate": {"e": true},
                "copper-plate": {"e": true},
                "transport-belt": {"e": true},
                "inserter": {"e": true},
                "fast-inserter": {"e": true},
                "small-electric-pole": {"e": true},
                "lab": {"e": true}
            }),
        );
        let s12_packs = research_closure_ingredients(&tech, &tech.techs["asteroid-reprocessing"]);
        assert_eq!(s12_packs.len(), 5);
        assert!(!s12_packs.contains_key("military-science-pack"));

        let s14_packs = research_closure_ingredients(&tech, &tech.techs["planet-discovery-aquilo"]);
        assert_eq!(s14_packs.len(), 10);
        assert!(s14_packs.contains_key("military-science-pack"));

        let s15_packs =
            research_closure_ingredients(&tech, &tech.techs["stellar-discovery-solar-system-edge"]);
        assert_eq!(s15_packs.len(), 11);
        assert!(s15_packs.contains_key("military-science-pack"));

        assert!(is_off_planet_science_pack("metallurgic-science-pack"));
        assert!(is_off_planet_science_pack("space-science-pack"));
        assert!(!is_off_planet_science_pack("automation-science-pack"));

        // 2) reclaim_incompatible_lab_supply + off-planet guard on Nauvis bus.
        let data = crate::rules::gamedata::bundled_space_age();
        let initial_packs = vec![
            "automation-science-pack".to_string(),
            "logistic-science-pack".to_string(),
            "chemical-science-pack".to_string(),
        ];
        let supply: IndexMap<String, f64> =
            initial_packs.iter().map(|p| (p.clone(), 0.25)).collect();
        let mut bus = BusManager::create(
            0,
            0,
            &initial_packs,
            "transport-belt",
            6,
            4,
            "small-electric-pole",
            &supply,
            data.clone(),
            true,
        )
        .unwrap();
        let landing_lay = build_landing(&LandingSpec::new("space-science-pack", 0.25), &data).unwrap();
        bus.add_module(&landing_lay, Some("p10:s63-landing"), "landing", Some(0)).unwrap();
        // Stage 10 4-pack lab chain consumes 0.25/s on red/green/blue/space -> leaves 0 spare.
        let stage10_labs = production::layout(
            "lab_chain",
            &json!({
                "labs": 8,
                "packs": [
                    "automation-science-pack", "logistic-science-pack",
                    "chemical-science-pack", "space-science-pack"
                ],
                "rates": {
                    "automation-science-pack": 0.25, "logistic-science-pack": 0.25,
                    "chemical-science-pack": 0.25, "space-science-pack": 0.25
                },
                "belt": "transport-belt", "inserter": "fast-inserter",
                "chain_inserter": "fast-inserter", "pole": "small-electric-pole",
            }),
            &data,
        )
        .unwrap();
        bus.add_module(&stage10_labs, Some("p10:labs-4"), "lab_chain", None).unwrap();

        let mut avail = IndexMap::new();
        reclaim_incompatible_lab_supply(&bus.state, &tech.techs["asteroid-reprocessing"], &data, &mut avail);
        assert!(avail.get("automation-science-pack").copied().unwrap_or(0.0) >= 0.24);
        assert!(avail.get("chemical-science-pack").copied().unwrap_or(0.0) >= 0.24);
        assert!(avail.get("space-science-pack").copied().unwrap_or(0.0) >= 0.24);

        // Plan asteroid-reprocessing BEFORE metallurgic-science-pack lane exists -> clear error, no solver call.
        struct MinimalBridge;
        impl Bridge for MinimalBridge {
            fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 1})),
                    "export_prototypes" => Ok(json!({})),
                    "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": false})),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "enemy_bases" => Ok(json!({"bases": [], "demolishers": []})),
                    "power_budget" => Ok(json!({"ok": true, "generation_kw": 100000.0, "consumption_kw": 1000.0, "margin_kw": 99000.0})),
                    "science_bottleneck" => Ok(json!({"ok": true, "bottleneck": null, "packs": {}})),
                    "scan_area" => {
                        let a = _args["area"].as_array().unwrap();
                        let x0 = a[0][0].as_i64().unwrap();
                        let y0 = a[0][1].as_i64().unwrap();
                        let x1 = a[1][0].as_i64().unwrap();
                        let y1 = a[1][1].as_i64().unwrap();
                        let w = (x1 - x0).max(1) as usize;
                        let h = (y1 - y0).max(1) as usize;
                        Ok(json!({"x0": x0, "y0": y0, "rows": vec![".".repeat(w); h]}))
                    }
                    other => Err(Error::Command(format!("unexpected call: {other}"))),
                }
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "fai-stage12-plan-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "nauvis");
        let did = "bus-nauvis-orbit".to_string();
        let mut tx = WorldTransaction::new("seed-bus");
        tx.district_data_updates.insert(did.clone(), json!({"bus_state": serde_json::to_value(&bus.state).unwrap()}));
        store.commit(&tx, Some("nauvis")).unwrap();

        let settings = Arc::new(RwLock::new(Settings { surface: "nauvis".into(), ..Default::default() }));
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            Arc::new(MinimalBridge),
            Some(data.clone()),
            Some(tech.clone()),
        ));
        perception.ensure_live().unwrap();
        perception.set_data(data.clone());
        perception.set_tech(tech.clone());
        let ctx = LogisticsContext::new(settings, perception, Some(store.clone()), Some(did.clone()), None);

        let missing_err = plan(
            &ctx,
            "research",
            &json!({"tech": "asteroid-reprocessing", "labs": 8, "mine": false, "reuse": true, "measure": false, "import": false}),
        )
        .unwrap_err()
        .to_string();
        assert!(
            missing_err.contains("metallurgic-science-pack") && missing_err.contains("setup_route"),
            "expected off-planet guard error, got: {missing_err}"
        );

        // Now upgrade p10:s63-landing with metallurgic-science-pack and re-plan -> succeeds with
        // ONLY the 8-lab step (zero duplicate Red/Green/Blue factories!).
        bus.add_landing_export("p10:s63-landing", "metallurgic-science-pack", 0.5, "fast-inserter", "small-electric-pole").unwrap();
        let mut tx2 = WorldTransaction::new("upgrade-landing");
        tx2.district_data_updates.insert(did.clone(), json!({"bus_state": serde_json::to_value(&bus.state).unwrap()}));
        store.commit(&tx2, Some("nauvis")).unwrap();

        let ok_plan = plan(
            &ctx,
            "research",
            &json!({"tech": "asteroid-reprocessing", "labs": 8, "mine": false, "reuse": true, "measure": false, "import": false}),
        )
        .expect("stage12 research plan should succeed reusing bus lanes + upgraded landing pad");
        let saved = store.plans(Some("nauvis")).unwrap();
        let rec = saved.get(ok_plan["id"].as_str().unwrap()).unwrap();
        let prod_steps: Vec<&str> = rec
            .plan
            .steps
            .iter()
            .filter(|s| !matches!(s.kind.as_str(), "lab_chain" | "sa_biolab" | "research" | "power"))
            .map(|s| s.kind.as_str())
            .collect();
        assert!(
            prod_steps.is_empty(),
            "reclaimed Stage 10 bus lanes should avoid rebuilding Red/Green/Blue chains, got extra steps: {prod_steps:?}"
        );
        let lab_step = rec.plan.steps.iter().find(|s| s.kind == "lab_chain").unwrap();
        assert_eq!(lab_step.params.get("_share_inputs"), Some(&json!(true)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage12_research_handles_four_decimal_supply_and_retires_mid_bus_labs() {
        use crate::core::{Bridge, Settings};
        use crate::geometry::bus_layout::BusManager;
        use crate::geometry::templates::landing::{build_landing, LandingSpec};
        use crate::rules::gamedata::bundled_space_age;
        use crate::rules::TechState;
        use crate::world::WorldStore;
        use std::sync::{Arc, RwLock};

        let data = bundled_space_age();
        let tech = TechState::from_export(
            &json!({
                "asteroid-reprocessing": {
                    "i": [
                        ["automation-science-pack", 1], ["logistic-science-pack", 1],
                        ["chemical-science-pack", 1], ["space-science-pack", 1],
                        ["metallurgic-science-pack", 1]
                    ],
                    "n": 1000, "s": 60.0, "p": [], "u": []
                }
            }),
            &json!({
                "automation-science-pack": {"e": true},
                "logistic-science-pack": {"e": true},
                "chemical-science-pack": {"e": true},
                "iron-plate": {"e": true},
                "copper-plate": {"e": true},
                "transport-belt": {"e": true},
                "inserter": {"e": true},
                "fast-inserter": {"e": true},
                "small-electric-pole": {"e": true},
                "lab": {"e": true}
            }),
        );
        // Mirror four-decimal rounded metered rates (0.1333 vs 8/60 = 0.133333...) on a long bus.
        let initial_packs = vec![
            "automation-science-pack".to_string(),
            "logistic-science-pack".to_string(),
            "chemical-science-pack".to_string(),
        ];
        let mut supply = IndexMap::new();
        for p in &initial_packs {
            supply.insert(p.clone(), 0.1333);
        }
        let mut bus = BusManager::create(
            0,
            0,
            &initial_packs,
            "transport-belt",
            6,
            4,
            "small-electric-pole",
            &supply,
            data.clone(),
            true,
        )
        .unwrap();
        let landing_lay = build_landing(&LandingSpec::new("space-science-pack", 0.25), &data).unwrap();
        bus.add_module(&landing_lay, Some("p10:s63-landing"), "landing", Some(0)).unwrap();
        let stage10_labs = production::layout(
            "lab_chain",
            &json!({
                "labs": 8,
                "packs": [
                    "automation-science-pack", "logistic-science-pack",
                    "chemical-science-pack", "space-science-pack"
                ],
                "rates": {
                    "automation-science-pack": 0.13333333333333333,
                    "logistic-science-pack": 0.13333333333333333,
                    "chemical-science-pack": 0.13333333333333333,
                    "space-science-pack": 0.13333333333333333
                },
                "belt": "transport-belt", "inserter": "fast-inserter",
                "chain_inserter": "fast-inserter", "pole": "small-electric-pole",
            }),
            &data,
        )
        .unwrap();
        bus.add_module(&stage10_labs, Some("p12:s29-labs"), "lab_chain", None).unwrap();
        // Add a downstream module > 64 tiles east (consuming no science packs) so p12:s29-labs sits mid-bus.
        let mut far_lay = Layout { name: "far".into(), ..Default::default() };
        far_lay.place(&data, "steel-chest", 0, 0, crate::geometry::templates::base::N, "").unwrap();
        bus.add_module(&far_lay, Some("p18:far-mod"), "module", Some(220)).unwrap();
        bus.add_landing_export("p10:s63-landing", "metallurgic-science-pack", 0.5, "fast-inserter", "small-electric-pole").unwrap();

        struct MinimalBridge;
        impl Bridge for MinimalBridge {
            fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 1})),
                    "export_prototypes" => Ok(json!({})),
                    "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": false})),
                    "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                    "enemy_bases" => Ok(json!({"bases": [], "demolishers": []})),
                    "power_budget" => Ok(json!({"ok": true, "generation_kw": 100000.0, "consumption_kw": 1000.0, "margin_kw": 99000.0})),
                    "science_bottleneck" => Ok(json!({"ok": true, "bottleneck": null, "packs": {}})),
                    "scan_area" => {
                        let a = _args["area"].as_array().unwrap();
                        let x0 = a[0][0].as_i64().unwrap();
                        let y0 = a[0][1].as_i64().unwrap();
                        let x1 = a[1][0].as_i64().unwrap();
                        let y1 = a[1][1].as_i64().unwrap();
                        let w = (x1 - x0).max(1) as usize;
                        let h = (y1 - y0).max(1) as usize;
                        Ok(json!({"x0": x0, "y0": y0, "rows": vec![".".repeat(w); h]}))
                    }
                    other => Err(Error::Command(format!("unexpected call: {other}"))),
                }
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "fai-stage12-retire-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "nauvis");
        let did = "bus-nauvis-orbit".to_string();
        let mut tx = WorldTransaction::new("seed-bus");
        tx.district_data_updates.insert(did.clone(), json!({"bus_state": serde_json::to_value(&bus.state).unwrap()}));
        store.commit(&tx, Some("nauvis")).unwrap();

        let settings = Arc::new(RwLock::new(Settings { surface: "nauvis".into(), ..Default::default() }));
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            Arc::new(MinimalBridge),
            Some(data.clone()),
            Some(tech.clone()),
        ));
        perception.ensure_live().unwrap();
        perception.set_data(data.clone());
        perception.set_tech(tech.clone());
        let ctx = LogisticsContext::new(settings, perception, Some(store.clone()), Some(did.clone()), None);

        let ok_plan = plan(
            &ctx,
            "research",
            &json!({"tech": "asteroid-reprocessing", "labs": 8, "mine": false, "reuse": true, "measure": false, "import": false}),
        )
        .expect("four-decimal rounded lanes should avoid rebuilding R/G/B and retire mid-bus labs");
        let saved = store.plans(Some("nauvis")).unwrap();
        let rec = saved.get(ok_plan["id"].as_str().unwrap()).unwrap();
        let non_power_steps: Vec<&PlanStep> = rec
            .plan
            .steps
            .iter()
            .filter(|s| s.kind != "power")
            .collect();
        let kinds: Vec<&str> = non_power_steps.iter().map(|s| s.kind.as_str()).collect();
        assert_eq!(kinds, vec!["research", "demolish_module", "lab_chain"]);
        assert_eq!(non_power_steps[1].params["module_id"], json!("p12:s29-labs"));
        assert!(non_power_steps[2].needs.contains(&non_power_steps[1].id));

        // Verify the 5-pack 8-lab layout keeps height <= 6 and fits into the demolished bay.
        let new_lay = production::layout("lab_chain", &json!(non_power_steps[2].params), &data).unwrap();
        assert!(new_lay.size().0 <= 35, "expected 5-pack 8-lab width <= 35, got {}", new_lay.size().0);
        assert!(new_lay.size().1 <= 6, "expected 5-pack 8-lab height <= 6, got {}", new_lay.size().1);
        let old_x = bus.state.modules.iter().find(|m| m.id == "p12:s29-labs").unwrap().x;
        bus.remove_module("p12:s29-labs").unwrap();
        let placed = bus.add_module(&new_lay, Some("p19:s1-labs"), "lab_chain", Some(old_x)).unwrap();
        assert!(placed.report.ok(), "in-place 5-pack lab placement must validate cleanly");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn aquilo_prebuilt_heating_tower_gets_fuel_link_and_rocket_part_pad_unloaders() {
        let data = crate::rules::gamedata::bundled_space_age();
        // 1) find_unfed_aquilo_heating_tower detects Call 17 pre-built heating_tower_power
        //    and clears once a cross-plan belt_link feeds its "fuel" port.
        let mut ht_step = PlanStep::new("s1-power", "heating_tower_power", "加热塔发电");
        ht_step.status = "done".into();
        ht_step.params.insert(
            "_ports".into(),
            json!([{"port": "fuel", "kind": "in", "at": [42, -10], "d": 4, "items": ["solid-fuel"]}]),
        );
        let mut p1 = Plan::new("p1", "direct:power:power", 10.0);
        p1.district_id = "bus-aquilo-cryogenics".into();
        p1.steps.push(ht_step);
        let mut existing = IndexMap::new();
        existing.insert(
            "p1".into(),
            crate::world::PlanRecord {
                plan_id: "p1".into(),
                product: p1.product.clone(),
                rate: p1.rate,
                status: "done".into(),
                pending_hooks: vec![],
                plan: p1,
            },
        );
        assert_eq!(
            find_unfed_aquilo_heating_tower(&existing, "bus-aquilo-cryogenics"),
            Some(("p1".into(), "s1-power".into(), (42, -10), 4))
        );
        let mut link = belt_link_for("s1-power-fuel-line", "s1-power-fuel-export", "out", "s1-power", "fuel", "transport-belt");
        link.params.insert("_to_plan".into(), json!("p1"));
        let mut p2 = Plan::new("p2", "cryogenic-science-pack", 0.5);
        p2.district_id = "bus-aquilo-cryogenics".into();
        p2.steps.push(link);
        existing.insert(
            "p2".into(),
            crate::world::PlanRecord {
                plan_id: "p2".into(),
                product: p2.product.clone(),
                rate: p2.rate,
                status: "planned".into(),
                pending_hooks: vec![],
                plan: p2,
            },
        );
        assert_eq!(find_unfed_aquilo_heating_tower(&existing, "bus-aquilo-cryogenics"), None);

        // 2) Aquilo rocket-part solves cleanly via imported solids and auto-emits pad_unloader + belt_link
        //    ONLY when an AI cargo-landing-pad exists (preserving standalone s7 compatibility).
        for has_pad in [true, false] {
            let mut compiler = Compiler {
                data: data.clone(),
                tech: Arc::new(TechState::everything()),
                bus: None,
                plan: Plan::new("p3", "rocket-part", 0.1),
                tier: Tiers {
                    belt: "fast-transport-belt".into(),
                    inserter: "fast-inserter".into(),
                    pole: "medium-electric-pole".into(),
                },
                available: IndexMap::new(),
                mine: true,
                modules: "none".into(),
                meters: true,
                beacons: false,
                assembler: "assembling-machine-3".into(),
                furnace: "electric-furnace".into(),
                surface: "aquilo".into(),
                recipe_overrides: IndexMap::new(),
                exclude_recipes: Vec::new(),
                instant_research: false,
                has_landing_pad: has_pad,
            };
            compiler.production("rocket-part", 0.1, true).unwrap();
            let raw_items: HashSet<String> = compiler
                .plan
                .steps
                .iter()
                .filter(|s| s.kind == "raw_lane")
                .flat_map(|s| s.outputs.keys().cloned())
                .collect();
            assert_eq!(
                raw_items,
                HashSet::from([
                    "low-density-structure".to_string(),
                    "processing-unit".to_string(),
                    "rocket-fuel".to_string(),
                ])
            );
            let silo = compiler.plan.steps.iter().find(|s| s.kind == "silo").expect("aquilo silo");
            assert_eq!(silo.params.get("aquilo_heat"), Some(&json!(true)));
            let unloaders: HashSet<String> = compiler
                .plan
                .steps
                .iter()
                .filter(|s| s.kind == "pad_unloader")
                .filter_map(|s| s.item.clone())
                .collect();
            let links = compiler.plan.steps.iter().filter(|s| s.kind == "belt_link").count();
            if has_pad {
                assert_eq!(unloaders, raw_items);
                assert_eq!(links, 3);
            } else {
                assert!(unloaders.is_empty());
                assert_eq!(links, 0);
            }
        }
    }

    #[test]
    fn gleba_carbon_fiber_and_aquilo_six_dreadnought_parts_and_nauvis_refined_concrete_compile_cleanly() {
        let data = crate::rules::gamedata::bundled_space_age();
        let tier = Tiers {
            belt: "fast-transport-belt".into(),
            inserter: "fast-inserter".into(),
            pole: "medium-electric-pole".into(),
        };

        // 1) Gleba carbon-fiber: iron-bacteria (outputs spoilage, purges iron-bacteria) -> burnt-spoilage -> carbon-fiber.
        let mut gleba = Compiler {
            data: data.clone(),
            tech: Arc::new(TechState::everything()),
            bus: None,
            plan: Plan::new("pg", "carbon-fiber", 0.25),
            tier: tier.clone(),
            available: IndexMap::new(),
            mine: true,
            modules: "none".into(),
            meters: true,
            beacons: false,
            assembler: "assembling-machine-2".into(),
            furnace: "electric-furnace".into(),
            surface: "gleba".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: false,
        };
        gleba.production("carbon-fiber", 0.25, true).unwrap();
        gleba.reconnect_farm_seeds();
        gleba.finish_chemistry("carbon-fiber").unwrap();
        assert!(
            !gleba.plan.steps.iter().any(|s| s.kind == "raw_lane" && s.outputs.contains_key("spoilage")),
            "Gleba carbon-fiber must craft spoilage via iron-bacteria instead of emitting an empty raw_lane(spoilage)"
        );
        let spoil_step = gleba
            .plan
            .steps
            .iter()
            .find(|s| s.params.get("recipe") == Some(&json!("iron-bacteria")))
            .expect("iron-bacteria step for spoilage");
        assert_eq!(spoil_step.item.as_deref(), Some("spoilage"));
        let spoil_lay = production::layout(&spoil_step.kind, &json!(spoil_step.params), &data).unwrap();
        assert!(spoil_lay.ports.iter().any(|p| p.kind == "out" && p.items == vec!["spoilage"]));
        assert!(
            spoil_lay.entities.iter().any(|e| {
                e.role == "spoilage"
                    && (e.filter.as_deref() == Some("iron-bacteria")
                        || e.filters.as_ref().is_some_and(|fs| {
                            fs.iter().any(|f| f == "iron-bacteria")
                                && !fs.iter().any(|f| f == "spoilage")
                        }))
            }),
            "spoilage-producing biochamber must purge iron-bacteria (and spoiled iron-ore), not steal spoilage"
        );

        // 2) Nauvis refined-concrete (3 solid inputs + water in chemical_cell) & barrel.
        for (prod, rate) in [("refined-concrete", 0.5), ("barrel", 0.2)] {
            let mut nauv = Compiler {
                data: data.clone(),
                tech: Arc::new(TechState::everything()),
                bus: None,
                plan: Plan::new("pn", prod, rate),
                tier: tier.clone(),
                available: IndexMap::new(),
                mine: true,
                modules: "none".into(),
                meters: true,
                beacons: false,
                assembler: "assembling-machine-3".into(),
                furnace: "electric-furnace".into(),
                surface: "nauvis".into(),
                recipe_overrides: IndexMap::new(),
                exclude_recipes: Vec::new(),
                instant_research: false,
                has_landing_pad: true,
            };
            nauv.production(prod, rate, true)
                .unwrap_or_else(|e| panic!("nauvis {prod}: {e}"));
            nauv.finish_chemistry(prod)
                .unwrap_or_else(|e| panic!("nauvis {prod} chem: {e}"));
        }

        // 3) All 6 Aquilo-only dreadnought items compile cleanly with Aquilo heat + pad_unloader!
        for (prod, rate) in [
            ("cryogenic-plant", 0.02),
            ("fusion-reactor", 0.005),
            ("fusion-generator", 0.01),
            ("fusion-power-cell", 0.05),
            ("fluoroketone-cold-barrel", 0.1),
            ("railgun-turret", 0.01),
        ] {
            let mut aq = Compiler {
                data: data.clone(),
                tech: Arc::new(TechState::everything()),
                bus: None,
                plan: Plan::new("pa", prod, rate),
                tier: tier.clone(),
                available: IndexMap::new(),
                mine: true,
                modules: "none".into(),
                meters: true,
                beacons: false,
                assembler: "assembling-machine-3".into(),
                furnace: "electric-furnace".into(),
                surface: "aquilo".into(),
                recipe_overrides: IndexMap::new(),
                exclude_recipes: Vec::new(),
                instant_research: false,
                has_landing_pad: true,
            };
            aq.production(prod, rate, true)
                .unwrap_or_else(|e| panic!("aquilo {prod}: {e}"));
            aq.finish_chemistry(prod)
                .unwrap_or_else(|e| panic!("aquilo {prod} chem: {e}"));
            assert!(
                aq.plan.steps.iter().any(|s| s.outputs.contains_key(prod)),
                "aquilo {prod} must emit producer step"
            );
            assert!(
                aq.plan.steps.iter().any(|s| s.kind == "pad_unloader"),
                "aquilo {prod} must auto-emit pad_unloader for imported solids"
            );
        }
    }

    #[test]
    fn vulcanus_native_chemistry_bootstrap_stone_buffer_and_no_gleba_imports() {
        let data = crate::rules::gamedata::bundled_space_age();
        let tier = Tiers {
            belt: "fast-transport-belt".into(),
            inserter: "fast-inserter".into(),
            pole: "medium-electric-pole".into(),
        };

        // 1) Pre-big-mining-drill tungsten-carbide uses pure-vanilla rock_unloader + belt_link.
        let pre_bmd_tech = TechState::from_export(
            &json!({
                "tungsten-carbide": {"r": true, "u": ["carbon", "tungsten-carbide"]},
                "big-mining-drill": {"r": false, "p": ["foundry"], "u": ["big-mining-drill"]},
            }),
            &json!({
                "carbon": {"e": true},
                "tungsten-carbide": {"e": true},
                "assembling-machine-2": {"e": true},
                "chemical-plant": {"e": true},
                "electric-mining-drill": {"e": true},
                "pumpjack": {"e": true},
                "fast-transport-belt": {"e": true},
                "fast-underground-belt": {"e": true},
                "fast-splitter": {"e": true},
                "fast-inserter": {"e": true},
                "medium-electric-pole": {"e": true},
                "pipe": {"e": true},
                "pipe-to-ground": {"e": true},
                "big-mining-drill": {"e": false},
            }),
        );
        let mut carbide = Compiler {
            data: data.clone(),
            tech: Arc::new(pre_bmd_tech.clone()),
            bus: None,
            plan: Plan::new("pv1", "tungsten-carbide", 1.0),
            tier: tier.clone(),
            available: IndexMap::new(),
            mine: true,
            modules: "none".into(),
            meters: false,
            beacons: false,
            assembler: "assembling-machine-2".into(),
            furnace: "electric-furnace".into(),
            surface: "vulcanus".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: true,
        };
        carbide.production("tungsten-carbide", 1.0, true).unwrap();
        carbide.finish_chemistry("tungsten-carbide").unwrap();
        assert!(
            carbide.plan.steps.iter().any(|s| s.kind == "rock_unloader"),
            "pre-big-mining-drill tungsten-carbide must emit rock_unloader"
        );
        assert!(
            !carbide.plan.steps.iter().any(|s| s.kind == "mining"
                && s.params.get("drill").and_then(Json::as_str) == Some("big-mining-drill")),
            "pre-big-mining-drill tungsten-carbide must not require locked big-mining-drill"
        );

        // 2) Vulcanus foundry, big-mining-drill, metallurgic-science-pack, and rocket-part
        //    all compile natively using simple-coal-liquefaction + steam-condensation + stone buffer,
        //    with zero Gleba bio-recipes or offshore-water assumptions.
        for (prod, rate, expect_stone_buffer) in [
            ("foundry", 0.01, true),
            ("big-mining-drill", 0.01, true),
            ("metallurgic-science-pack", 0.5, true),
            ("rocket-part", 0.1, true),
        ] {
            let mut vulc = Compiler {
                data: data.clone(),
                tech: Arc::new(TechState::everything()),
                bus: None,
                plan: Plan::new("pv", prod, rate),
                tier: tier.clone(),
                available: IndexMap::new(),
                mine: true,
                modules: "none".into(),
                meters: false,
                beacons: false,
                assembler: "assembling-machine-2".into(),
                furnace: "electric-furnace".into(),
                surface: "vulcanus".into(),
                recipe_overrides: IndexMap::new(),
                exclude_recipes: Vec::new(),
                instant_research: false,
                has_landing_pad: true,
            };
            vulc.production(prod, rate, true)
                .unwrap_or_else(|e| panic!("vulcanus {prod}: {e}"));
            vulc.finish_chemistry(prod)
                .unwrap_or_else(|e| panic!("vulcanus {prod} chem: {e}"));
            vulc.append_vulcanus_stone_buffer(prod)
                .unwrap_or_else(|e| panic!("vulcanus {prod} stone buffer: {e}"));
            crate::execution::fluid_step::append_surface_feeds(&mut vulc.plan, "vulcanus", &data, true)
                .unwrap_or_else(|e| panic!("vulcanus {prod} feeds: {e}"));
            assert!(
                !vulc.plan.steps.iter().any(|s| s.kind == "sa_biochamber"),
                "vulcanus {prod} must never pick Gleba biochamber recipes"
            );
            assert!(
                !vulc.plan.steps.iter().any(|s| s.kind == "fluid"
                    && s.id.ends_with("-fluid-water")
                    && s.params.get("from").is_none()),
                "vulcanus {prod} must never attempt raw offshore water"
            );
            let vulc_ores = data.raw_resources_for_surface("vulcanus");
            for s in &vulc.plan.steps {
                if s.kind == "mining" {
                    let target_id = s.params.get("for").and_then(Json::as_str).unwrap_or("");
                    if let Some(target_step) = vulc.plan.steps.iter().find(|t| t.id == target_id) {
                        for port in &target_step.external {
                            for item in port["items"].as_array().into_iter().flatten().filter_map(Json::as_str) {
                                assert!(
                                    vulc_ores.contains(item),
                                    "vulcanus {prod} step {} must not mine non-native ore {item}",
                                    s.id
                                );
                            }
                        }
                    }
                }
            }
            for raw_item in ["calcite", "coal"] {
                let raw_lanes = vulc
                    .plan
                    .steps
                    .iter()
                    .filter(|s| {
                        s.kind == "raw_lane"
                            && s.params.get("item").and_then(Json::as_str) == Some(raw_item)
                    })
                    .count();
                assert!(
                    raw_lanes <= 1,
                    "vulcanus {prod} should consolidate {raw_item} into at most 1 raw_lane (got {raw_lanes})"
                );
            }
            for s in &vulc.plan.steps {
                if let Some(th) = s
                    .params
                    .get("fluid_gate")
                    .and_then(|g| g.get("threshold"))
                    .and_then(Json::as_i64)
                {
                    assert!(
                        th <= 500,
                        "vulcanus {prod} step {} cracking gate threshold {th} is too high for simple-coal-liquefaction warmup",
                        s.id
                    );
                }
            }
            if expect_stone_buffer {
                let buf_idx = vulc
                    .plan
                    .steps
                    .iter()
                    .position(|s| s.kind == "byproduct_buffer")
                    .unwrap_or_else(|| panic!("vulcanus {prod} must emit stone byproduct_buffer"));
                let last_stone_idx = vulc
                    .plan
                    .steps
                    .iter()
                    .enumerate()
                    .filter(|(idx, s)| {
                        *idx != buf_idx
                            && (s.outputs.contains_key("stone") || s.inputs.contains_key("stone"))
                    })
                    .map(|(idx, _)| idx)
                    .max()
                    .expect("stone producer must exist before byproduct_buffer");
                assert_eq!(
                    buf_idx,
                    last_stone_idx + 1,
                    "vulcanus {prod} stone byproduct_buffer should be placed immediately after last stone step"
                );
                assert_eq!(
                    vulc.plan.steps[buf_idx].params.get("_overflow_lava"),
                    Some(&json!(true)),
                    "vulcanus {prod} stone byproduct_buffer must guarantee a lava overflow sink"
                );
            }
        }
    }

    #[test]
    fn aquilo_cruiser_and_shattered_dreadnought_plan_platform_pure_vanilla() {
        let data = crate::rules::gamedata::bundled_space_age();
        let tier = Tiers {
            belt: "fast-transport-belt".into(),
            inserter: "fast-inserter".into(),
            pole: "medium-electric-pole".into(),
        };

        // 1) aquilo_cruiser fails clearly without carbon-fiber, then compiles cleanly with it.
        let cruiser_supply = prepare_ground_supply("aquilo_cruiser", 1800.0, 20, "nauvis", &data).unwrap();
        assert_eq!(cruiser_supply.bill["uranium-fuel-cell"], 20);
        assert!(cruiser_supply.bill["rocket"] >= 3000);
        assert!(cruiser_supply.bill["piercing-rounds-magazine"] >= 1000);
        assert!(cruiser_supply.bill["repair-pack"] >= 100);
        let mut missing_cf = Compiler {
            data: data.clone(),
            tech: Arc::new(TechState::everything()),
            bus: None,
            plan: Plan::new("pc0", "platform:aquilo_cruiser", 0.0),
            tier: tier.clone(),
            available: IndexMap::new(),
            mine: true,
            modules: "none".into(),
            meters: true,
            beacons: false,
            assembler: "assembling-machine-3".into(),
            furnace: "electric-furnace".into(),
            surface: "nauvis".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: true,
        };
        let err = missing_cf.platform_depot(&cruiser_supply, false).unwrap_err().to_string();
        assert!(err.contains("carbon-fiber"), "expected carbon-fiber guard, got: {err}");

        let mut cruiser = Compiler {
            data: data.clone(),
            tech: Arc::new(TechState::everything()),
            bus: None,
            plan: Plan::new("pc1", "platform:aquilo_cruiser", 0.0),
            tier: tier.clone(),
            available: IndexMap::from([("carbon-fiber".into(), 1.0)]),
            mine: true,
            modules: "none".into(),
            meters: true,
            beacons: false,
            assembler: "assembling-machine-3".into(),
            furnace: "electric-furnace".into(),
            surface: "nauvis".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: true,
        };
        let cruiser_imported = cruiser.platform_depot(&cruiser_supply, false).unwrap();
        assert!(cruiser_imported.is_empty());
        let rt = cruiser
            .plan
            .steps
            .iter()
            .find(|s| s.item.as_deref() == Some("rocket-turret"))
            .expect("aquilo_cruiser must compile 5-ingredient rocket-turret");
        let rt_lay = production::layout(&rt.kind, &json!(rt.params), &data).unwrap();
        assert!(rt_lay.collisions().is_empty(), "rocket-turret layout collisions: {:?}", rt_lay.collisions());
        assert_eq!(rt_lay.ports.iter().filter(|p| p.kind == "in").count(), 5);

        // 2) shattered_dreadnought separates all 6 Aquilo-only finished items into imported_items
        //    and compiles all Nauvis items (including rocket-turret, railgun-ammo, uranium-rounds-magazine).
        let dread_supply = prepare_ground_supply("shattered_dreadnought", 1800.0, 30, "nauvis", &data).unwrap();
        let mut dread = Compiler {
            data: data.clone(),
            tech: Arc::new(TechState::everything()),
            bus: None,
            plan: Plan::new("pd1", "platform:shattered_dreadnought", 0.0),
            tier,
            available: IndexMap::from([("carbon-fiber".into(), 1.0)]),
            mine: true,
            modules: "none".into(),
            meters: true,
            beacons: false,
            assembler: "assembling-machine-3".into(),
            furnace: "electric-furnace".into(),
            surface: "nauvis".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: true,
        };
        let imported = dread.platform_depot(&dread_supply, false).unwrap();
        let imported_set: HashSet<String> = imported.into_iter().collect();
        assert_eq!(
            imported_set,
            HashSet::from([
                "cryogenic-plant".to_string(),
                "fusion-reactor".to_string(),
                "fusion-generator".to_string(),
                "fusion-power-cell".to_string(),
                "fluoroketone-cold-barrel".to_string(),
                "railgun-turret".to_string(),
            ])
        );
        let depot = dread.plan.steps.iter().find(|s| s.kind == "depot").unwrap();
        assert!(depot.inputs.contains_key("rocket-turret"));
        assert!(depot.inputs.contains_key("railgun-ammo"));
        assert!(depot.inputs.contains_key("uranium-rounds-magazine"));
        assert!(!depot.inputs.contains_key("fusion-reactor"));
        assert!(!depot.inputs.contains_key("railgun-turret"));
    }

    #[test]
    fn uranium_fuel_cell_production_breaks_trigger_deadlock_and_wires_sulfuric_acid() {
        let data = crate::rules::gamedata::bundled_space_age();
        // Match real Stage 15 pre-call state: uranium-mining researched, uranium-processing
        // (mine-entity: uranium-ore trigger) and nuclear-power NOT yet researched.
        let tech = TechState::from_export(
            &json!({
                "uranium-mining": {"r": true},
                "uranium-processing": {
                    "p": ["uranium-mining"],
                    "tr": "mine-entity",
                    "u": ["centrifuge", "uranium-processing"]
                },
                "nuclear-power": {
                    "p": ["uranium-processing"],
                    "u": ["uranium-fuel-cell", "nuclear-reactor"]
                }
            }),
            &json!({}),
        );

        let tier = Tiers {
            belt: "fast-transport-belt".into(),
            inserter: "fast-inserter".into(),
            pole: "medium-electric-pole".into(),
        };
        let mut comp = Compiler {
            data: data.clone(),
            tech: Arc::new(tech),
            bus: None,
            plan: Plan::new("p-ufc", "uranium-fuel-cell", 0.01),
            tier: tier.clone(),
            available: IndexMap::new(),
            mine: true,
            modules: "none".into(),
            meters: true,
            beacons: false,
            assembler: "assembling-machine-2".into(),
            furnace: "steel-furnace".into(),
            surface: "nauvis".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: true,
        };
        comp.production("uranium-fuel-cell", 0.01, true).unwrap();
        comp.finish_chemistry("uranium-fuel-cell").unwrap();

        // 1) Raw uranium-ore lane + mine must precede `uranium` centrifuge and NOT depend on it.
        let raw_ore = comp
            .plan
            .steps
            .iter()
            .find(|s| s.kind == "raw_lane" && s.outputs.contains_key("uranium-ore"))
            .expect("must emit raw_lane(uranium-ore) to break trigger deadlock");
        assert!(
            !raw_ore.research.iter().any(|t| t == "uranium-processing"),
            "raw_lane(uranium-ore) must not wait on uranium-processing"
        );
        let ore_mine = comp
            .plan
            .steps
            .iter()
            .find(|s| s.kind == "mining" && s.params.get("for").and_then(Json::as_str) == Some(raw_ore.id.as_str()))
            .expect("must emit uranium-ore mining step");
        assert!(
            !ore_mine.research.iter().any(|t| t == "uranium-processing"),
            "uranium-ore mine must not wait on uranium-processing"
        );
        assert_eq!(ore_mine.params.get("_power_for_research"), Some(&json!(true)));
        let cent = comp
            .plan
            .steps
            .iter()
            .find(|s| s.kind == "uranium")
            .expect("must emit uranium centrifuge step");
        assert!(cent.needs.contains(&raw_ore.id), "centrifuge must depend on raw_lane(uranium-ore)");

        // 2) Sulfuric-acid chemical chain and fluid feed must be wired to the uranium-ore mine!
        assert!(
            comp.plan.steps.iter().any(|s| s.kind == "chemical_cell" && s.outputs.contains_key("sulfuric-acid")),
            "uranium-fuel-cell plan must include sulfuric-acid chemical_cell"
        );
        let acid_feed = comp
            .plan
            .steps
            .iter()
            .find(|s| s.kind == "fluid" && s.params.get("for").and_then(Json::as_str) == Some(ore_mine.id.as_str()))
            .expect("uranium-ore mine must receive sulfuric-acid fluid step");
        assert_eq!(acid_feed.params.get("_power_for_research"), Some(&json!(true)));

        // 3) Stage 15 aquilo_cruiser platform_depot must also wire sulfuric-acid to its uranium mine.
        let cruiser_supply = prepare_ground_supply("aquilo_cruiser", 1800.0, 20, "nauvis", &data).unwrap();
        let mut cruiser = Compiler {
            data: data.clone(),
            tech: Arc::new(TechState::everything()),
            bus: None,
            plan: Plan::new("p-cruiser-acid", "platform:aquilo_cruiser", 0.0),
            tier: tier.clone(),
            available: IndexMap::from([("carbon-fiber".into(), 1.0)]),
            mine: true,
            modules: "none".into(),
            meters: true,
            beacons: false,
            assembler: "assembling-machine-2".into(),
            furnace: "steel-furnace".into(),
            surface: "nauvis".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: true,
        };
        cruiser.platform_depot(&cruiser_supply, false).unwrap();
        let c_mine = cruiser
            .plan
            .steps
            .iter()
            .find(|s| {
                s.kind == "mining"
                    && s.params
                        .get("for")
                        .and_then(Json::as_str)
                        .and_then(|id| cruiser.plan.step(id))
                        .is_some_and(|p| p.kind == "uranium")
            })
            .expect("aquilo_cruiser depot must include uranium mine");
        assert!(
            cruiser
                .plan
                .steps
                .iter()
                .any(|s| s.kind == "fluid" && s.params.get("for").and_then(Json::as_str) == Some(c_mine.id.as_str())),
            "aquilo_cruiser uranium mine must be piped with sulfuric-acid"
        );
        // Dedicated uranium-acid source must keep internal battery/processing-unit sulfuric-acid
        // manifold balanced so check_platform_networks passes at execute_plan dispatch.
        crate::execution::chemical_network::check_platform_networks(&cruiser.plan, &data)
            .expect("aquilo_cruiser must pass check_platform_networks with balanced sulfuric-acid manifold");
        assert!(
            cruiser.plan.steps.iter().any(|s| {
                s.kind == "chemical_manifold"
                    && s.params.get("fluid").and_then(Json::as_str) == Some("sulfuric-acid")
            }),
            "aquilo_cruiser must emit a balanced sulfuric-acid chemical_manifold for battery/processing-unit"
        );
        let c_feed = cruiser
            .plan
            .steps
            .iter()
            .find(|s| s.kind == "fluid" && s.params.get("for").and_then(Json::as_str) == Some(c_mine.id.as_str()))
            .unwrap();
        let from_steps: Vec<&str> = c_feed.params["from"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["step"].as_str())
            .collect();
        assert!(!from_steps.is_empty());
        for sid in &from_steps {
            let src = cruiser.plan.step(sid).unwrap();
            assert_eq!(
                src.params.get("_uranium_acid_source"),
                Some(&json!(true)),
                "uranium mine fluid feed must connect only to dedicated _uranium_acid_source cell"
            );
        }
    }

    #[test]
    fn steam_36mw_splits_into_two_18mw_shoreline_units() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut comp = Compiler {
            data: data.clone(),
            tech: Arc::new(TechState::everything()),
            bus: None,
            plan: Plan::new("p-steam", "power", 36.0),
            tier: Tiers {
                belt: "fast-transport-belt".into(),
                inserter: "fast-inserter".into(),
                pole: "medium-electric-pole".into(),
            },
            available: IndexMap::new(),
            mine: true,
            modules: "none".into(),
            meters: true,
            beacons: false,
            assembler: "assembling-machine-2".into(),
            furnace: "steel-furnace".into(),
            surface: "nauvis".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: false,
        };
        comp.power(36.0, "steam").unwrap();
        let power_steps: Vec<_> = comp.plan.steps.iter().filter(|s| s.kind == "power").collect();
        assert_eq!(power_steps.len(), 2, "36 MW steam must split into 2 x 18 MW shoreline units");
        for step in &power_steps {
            assert_eq!(step.params["boilers"], json!(10));
            let lay = production::layout("power", &json!(step.params), &data).unwrap();
            let (w, h) = lay.size();
            assert!(w <= 40 && h <= 16, "each 18 MW steam unit must fit compact shoreline: {w}x{h}");
        }
        let mine_steps: Vec<_> = comp.plan.steps.iter().filter(|s| s.kind == "mining").collect();
        assert_eq!(mine_steps.len(), 2, "each 18 MW steam unit must have its own coal mining step");
    }

    #[test]
    fn reclaim_incompatible_lab_supply_keeps_lab_compatible_with_target_or_prereq() {
        use crate::geometry::bus_layout::{BusState, Lane, ModuleRec, TapRec};

        let data = crate::rules::gamedata::bundled_space_age();
        // Target requires R/G/B/Y; unresearched prereq requires R/G/Military.
        // An already-researched prereq and a trigger prereq are ignored.
        let tech = TechState::from_export(
            &json!({
                "already-done": {
                    "r": true,
                    "i": [["automation-science-pack", 1]]
                },
                "trigger-prereq": {
                    "tr": "mine-entity",
                    "p": ["already-done"]
                },
                "mil-prereq": {
                    "p": ["trigger-prereq"],
                    "i": [
                        ["automation-science-pack", 1],
                        ["logistic-science-pack", 1],
                        ["military-science-pack", 1]
                    ]
                },
                "target-tech": {
                    "p": ["mil-prereq"],
                    "i": [
                        ["automation-science-pack", 1],
                        ["logistic-science-pack", 1],
                        ["chemical-science-pack", 1],
                        ["utility-science-pack", 1]
                    ]
                }
            }),
            &json!({}),
        );
        let target = &tech.techs["target-tech"];
        let closure_techs = research_closure_techs(&tech, target);
        assert_eq!(closure_techs.len(), 2, "closure must include target + unresearched regular prereq only");

        let mk_lab = |id: &str, x: i64, packs: &[&str]| {
            let mut info = crate::core::Map::new();
            info.insert("packs".into(), json!(packs));
            ModuleRec {
                id: id.into(),
                name: id.into(),
                kind: "lab_chain".into(),
                x,
                y: 0,
                width: 10,
                height: 10,
                entities: vec![],
                ports: vec![],
                external: vec![],
                warnings: vec![],
                info,
            }
        };

        let mut bus = BusState::new(0, 0);
        // Three labs sharing R/G/B/Y/Military lanes (all fully demanded):
        // - lab-target: has R/G/B/Y (missing Military) -> CAN research target -> MUST NOT reclaim!
        // - lab-prereq: has R/G/Military (missing B/Y) -> CAN research prereq -> MUST NOT reclaim!
        // - lab-idle:   has R/G/B (missing Y for target AND missing Military for prereq) -> MUST reclaim!
        bus.modules.push(mk_lab(
            "lab-target",
            10,
            &[
                "automation-science-pack",
                "logistic-science-pack",
                "chemical-science-pack",
                "utility-science-pack",
            ],
        ));
        bus.modules.push(mk_lab(
            "lab-prereq",
            30,
            &[
                "automation-science-pack",
                "logistic-science-pack",
                "military-science-pack",
            ],
        ));
        bus.modules.push(mk_lab(
            "lab-idle",
            50,
            &[
                "automation-science-pack",
                "logistic-science-pack",
                "chemical-science-pack",
            ],
        ));

        let packs = [
            ("automation-science-pack", 0.6, &[("lab-target", 0.2), ("lab-prereq", 0.2), ("lab-idle", 0.2)][..]),
            ("logistic-science-pack", 0.6, &[("lab-target", 0.2), ("lab-prereq", 0.2), ("lab-idle", 0.2)][..]),
            ("chemical-science-pack", 0.4, &[("lab-target", 0.2), ("lab-idle", 0.2)][..]),
            ("utility-science-pack", 0.2, &[("lab-target", 0.2)][..]),
            ("military-science-pack", 0.2, &[("lab-prereq", 0.2)][..]),
        ];
        for (idx, (item, supply, taps)) in packs.iter().enumerate() {
            bus.lanes.push(Lane {
                index: idx as i64,
                item: (*item).into(),
                fc: 0,
                from_west: true,
                supply: *supply,
                demand: *supply,
                key: None,
                to_end: false,
                quota: false,
            });
            for (mi, (mid, rate)) in taps.iter().enumerate() {
                bus.taps.push(TapRec {
                    lane: idx as i64,
                    x: 10 + (mi as i64) * 20,
                    module: (*mid).into(),
                    port: format!("in:{item}"),
                    rate: *rate,
                    share_output: false,
                });
            }
        }

        let mut available = IndexMap::new();
        reclaim_incompatible_lab_supply_for_techs(&bus, &closure_techs, &data, &mut available);

        // Only lab-idle's 0.2/s of R/G/B may be reclaimed; lab-target (Y + R/G/B) and lab-prereq (Mil + R/G) must stay reserved!
        assert!((available.get("automation-science-pack").copied().unwrap_or(0.0) - 0.2).abs() < 1e-6, "{available:?}");
        assert!((available.get("logistic-science-pack").copied().unwrap_or(0.0) - 0.2).abs() < 1e-6, "{available:?}");
        assert!((available.get("chemical-science-pack").copied().unwrap_or(0.0) - 0.2).abs() < 1e-6, "{available:?}");
        assert!(available.get("utility-science-pack").is_none(), "lab-target utility pack must not be reclaimed: {available:?}");
        assert!(available.get("military-science-pack").is_none(), "lab-prereq military pack must not be reclaimed: {available:?}");
    }

    #[test]
    fn fulgora_rocket_part_uses_scrap_solid_fuel_not_crude_oil() {
        struct NoopBridge;
        impl crate::core::Bridge for NoopBridge {
            fn call(&self, _cmd: &str, _args: Json) -> Result<Json> {
                Ok(json!({}))
            }
        }
        let data = crate::rules::gamedata::bundled_space_age();
        let mut comp = Compiler {
            data: data.clone(),
            tech: Arc::new(TechState::everything()),
            bus: None,
            plan: Plan::new("p-fulg-rp", "rocket-part", 0.05),
            tier: Tiers {
                belt: "fast-transport-belt".into(),
                inserter: "inserter".into(),
                pole: "small-electric-pole".into(),
            },
            available: IndexMap::new(),
            mine: true,
            modules: "none".into(),
            meters: false,
            beacons: false,
            assembler: "assembling-machine-2".into(),
            furnace: "steel-furnace".into(),
            surface: "fulgora".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: true,
        };
        let spec = json!({
            "product": "rocket-part",
            "rate": 0.05,
            "solid_fuel": "gas",
            "oil_source": "crude",
            "reuse": false,
            "mine": true
        });
        let settings = Arc::new(std::sync::RwLock::new(crate::core::Settings::default()));
        let bridge = Arc::new(NoopBridge);
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(data),
            None,
        ));
        let owner = LogisticsContext::new(settings, perception, None, None, None);
        comp.configure(&spec, &owner, false).unwrap();
        assert!(
            !comp.recipe_overrides.contains_key("solid-fuel"),
            "fulgora must not override solid-fuel with petroleum-gas recipe"
        );
        comp.production("rocket-part", 0.05, true).unwrap();
        assert!(
            !comp
                .plan
                .steps
                .iter()
                .any(|s| s.title.contains("basic-oil-processing") || s.title.contains("solid-fuel-from-petroleum-gas")),
            "fulgora rocket-part must not plan crude-oil refineries: {:?}",
            comp.plan.steps.iter().map(|s| &s.title).collect::<Vec<_>>()
        );
        assert!(
            comp.plan
                .steps
                .iter()
                .any(|s| s.kind == "sa_scrap_recycler" && s.outputs.contains_key("solid-fuel")),
            "fulgora rocket-part must source solid-fuel from scrap recycling"
        );
    }

    #[test]
    fn fulgora_utility_science_needs_nothing_from_another_planet() {
        let mut comp = Compiler {
            data: crate::rules::gamedata::bundled_space_age(),
            tech: Arc::new(TechState::everything()),
            bus: None,
            plan: Plan::new("p-fulg-yellow", "utility-science-pack", 0.1),
            tier: Tiers { belt: "fast-transport-belt".into(), ..Tiers::default() },
            available: IndexMap::new(),
            mine: true,
            modules: "none".into(),
            meters: false,
            beacons: false,
            assembler: "assembling-machine-3".into(),
            furnace: "electric-furnace".into(),
            surface: "fulgora".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: true,
        };
        comp.production("utility-science-pack", 0.1, true).unwrap();
        let steps = &comp.plan.steps;
        assert!(!steps.iter().any(|s| s.inputs.contains_key("calcite") || s.outputs.contains_key("calcite")
            || s.outputs.keys().any(|item| item.starts_with("molten-"))));
        assert!(!comp.plan.warnings.iter().any(|w| w.contains("星际进口")), "{:?}", comp.plan.warnings);
        assert!(steps.iter().any(|s| s.outputs.contains_key("pipe") && s.kind == "module"));
    }

    #[test]
    fn electromagnetic_plants_are_counted_by_their_inserters() {
        let plants = |rate: f64| {
            let mut comp = Compiler {
                data: crate::rules::gamedata::bundled_space_age(),
                tech: Arc::new(TechState::everything()),
                bus: None,
                plan: Plan::new("p-circuits", "electronic-circuit", rate),
                tier: Tiers { belt: "fast-transport-belt".into(), inserter: "fast-inserter".into(), ..Tiers::default() },
                available: IndexMap::new(),
                mine: true,
                modules: "none".into(),
                meters: false,
                beacons: false,
                assembler: "assembling-machine-3".into(),
                furnace: "electric-furnace".into(),
                surface: "vulcanus".into(),
                recipe_overrides: IndexMap::new(),
                exclude_recipes: Vec::new(),
                instant_research: false,
                has_landing_pad: true,
            };
            comp.production("electronic-circuit", rate, true).unwrap();
            let machines: i64 = comp.plan.steps.iter()
                .filter(|s| s.kind == "sa_emp" && s.params["recipe"] == "electronic-circuit")
                .map(|s| s.params["machines"].as_i64().unwrap()).sum();
            (machines, comp.plan.warnings.iter().find(|w| w.contains("按机械臂吞吐")).cloned())
        };
        assert_eq!(plants(0.5), (1, None));
        assert_eq!(plants(2.0), (3, Some("electronic-circuit 按机械臂吞吐增加电磁工厂 1 → 3".into())));
    }

    #[test]
    fn fulgora_scrap_recycler_scales_void_capacity_for_electromagnetic_science() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut comp = Compiler {
            data,
            tech: Arc::new(TechState::everything()),
            bus: None,
            plan: Plan::new("p-fulg-void", "electromagnetic-science-pack", 0.11),
            tier: Tiers {
                belt: "fast-transport-belt".into(),
                ..Tiers::default()
            },
            available: IndexMap::new(),
            mine: true,
            modules: "none".into(),
            meters: false,
            beacons: false,
            assembler: "assembling-machine-2".into(),
            furnace: "steel-furnace".into(),
            surface: "fulgora".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: true,
        };
        comp.production("electromagnetic-science-pack", 0.11, true).unwrap();
        let scrap_step = comp
            .plan
            .steps
            .iter()
            .find(|s| {
                s.kind == "sa_scrap_recycler"
                    && s.params.get("input_item").and_then(Json::as_str) == Some(planetary::SCRAP)
            })
            .expect("electromagnetic-science-pack must emit a primary scrap recycler");
        let recyclers = scrap_step.params["recyclers"].as_i64().unwrap_or(0);
        let voids = scrap_step.params["void_recyclers"].as_i64().unwrap_or(0);
        let rate = scrap_step.params["in_rate"].as_f64().unwrap_or(0.0);
        assert!(recyclers >= 4, "expected >= 4 scrap recyclers, got {recyclers}");
        assert_eq!(
            voids,
            planetary::scrap_void_recyclers(rate),
            "void_recyclers must cover the full recursive recycling workload of every scrap product"
        );
        assert!(voids > ((recyclers + 1) / 2).clamp(2, 8), "new void bank must cover all-products-to-void with margin over the old half-capacity rule");
    }

    struct OverflowMockBridge {
        all_lava: bool,
    }

    impl crate::core::Bridge for OverflowMockBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 3600})),
                "set_config" | "export_prototypes" => Ok(json!({})),
                "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": false})),
                "read_map_tags" => Ok(json!({"tags": []})),
                "agent_status" => Ok(json!([])),
                "power_budget" => Ok(json!({"use_w": 1e6, "generators": {"solar-panel": 100}, "surface_solar_mult": 4.0})),
                "research_supply" => Ok(json!({})),
                "research_status" => Ok(json!({})),
                "enemy_mode" => Ok(json!({"no_enemies": true})),
                "terrain_detail" => Ok(json!({"tiles": [], "cliffs": []})),
                "scan_area" => {
                    let ((x0, y0), (x1, y1)): ((i64, i64), (i64, i64)) =
                        serde_json::from_value(args["area"].clone())?;
                    let mut rows = Vec::with_capacity((y1 - y0) as usize);
                    for y in y0..y1 {
                        let mut row = String::with_capacity((x1 - x0) as usize);
                        for x in x0..x1 {
                            let ch = if self.all_lava {
                                'L'
                            } else if (20..220).contains(&x) && (-40..70).contains(&y) {
                                // Lava wall directly east of bus-vulcanus-bootstrap at (0, 0).
                                'L'
                            } else {
                                '.'
                            };
                            row.push(ch);
                        }
                        rows.push(row);
                    }
                    Ok(json!({"x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows}))
                }
                other => Err(Error::Command(format!("unexpected overflow mock call: {other}"))),
            }
        }
    }

    fn setup_overflow_ctx(all_lava: bool, with_module: bool) -> (LogisticsContext, std::path::PathBuf) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fai-plan-overflow-{}-{}-{stamp}",
            std::process::id(),
            if all_lava { "lava" } else { "dry" }
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Arc::new(std::sync::RwLock::new(crate::core::Settings {
            surface: "vulcanus".into(),
            state_file: dir.join("world_state.json"),
            ..Default::default()
        }));
        let data = crate::rules::gamedata::bundled_space_age();
        let tech = TechState::from_export(
            &json!({}),
            &json!({
                "iron-plate": {"e": true},
                "copper-plate": {"e": true},
                "iron-gear-wheel": {"e": true},
                "assembling-machine-2": {"e": true},
                "electric-furnace": {"e": true},
                "stone-furnace": {"e": true},
                "transport-belt": {"e": true},
                "fast-transport-belt": {"e": true},
                "inserter": {"e": true},
                "fast-inserter": {"e": true},
                "small-electric-pole": {"e": true},
                "medium-electric-pole": {"e": true},
                "solar-panel": {"e": true},
                "accumulator": {"e": true},
                "electric-mining-drill": {"e": true}
            }),
        );
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            Arc::new(OverflowMockBridge { all_lava }),
            Some(data.clone()),
            Some(tech.clone()),
        ));
        perception.ensure_live().unwrap();
        perception.set_data(data.clone());
        perception.set_tech(tech);
        let store = crate::world::WorldStore::new(&dir, "vulcanus");
        let ctx = LogisticsContext::new(settings, perception, Some(store), None, None);

        let did = "bus-vulcanus-bootstrap";
        let owner = ctx.with_district(did);
        let mut bm = crate::geometry::bus_layout::BusManager::create(
            0,
            0,
            &["iron-plate".into()],
            "transport-belt",
            6,
            2,
            "small-electric-pole",
            &IndexMap::from([("iron-plate".into(), 2.0)]),
            data,
            true,
        )
        .unwrap();
        if with_module {
            bm.state.modules.push(crate::geometry::bus_layout::ModuleRec {
                id: "m0-seed".into(),
                name: "seed".into(),
                kind: "production".into(),
                x: 4,
                y: bm.state.geom().slot_y(),
                width: 12,
                height: 8,
                entities: Vec::new(),
                ports: Vec::new(),
                external: Vec::new(),
                warnings: Vec::new(),
                info: crate::core::Map::new(),
            });
            bm.state.end_x = 16;
        }
        let lease = district::lease_in(&owner, did, &bm, None).unwrap();
        let mut tx = WorldTransaction::new("seed-vulcanus-bootstrap");
        district::bus_delta(&owner, &bm, lease, &mut tx).unwrap();
        tx.set_active_district = Some(did.into());
        district::store(&owner).unwrap().commit(&tx, Some("vulcanus")).unwrap();
        (ctx, dir)
    }

    #[test]
    fn check_room_overflow_creates_branch_district_and_switches_active() {
        let (ctx, dir) = setup_overflow_ctx(false, true);
        let spec = json!({
            "product": "iron-gear-wheel",
            "district": "bus-vulcanus-bootstrap",
            "rate": 1.0,
            "power": "auto",
            "mine": true,
            "reuse": true,
            "measure": false
        });
        let out = plan(&ctx, "production", &spec).unwrap();
        assert_eq!(out["district"], json!("bus-vulcanus-bootstrap-2"));
        assert_eq!(out["overflow_from"], json!("bus-vulcanus-bootstrap"));
        assert!(
            out["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().unwrap_or("").contains("bus-vulcanus-bootstrap-2")),
            "expected overflow warning: {:?}",
            out["warnings"]
        );
        assert_eq!(ctx.active_district_id(), "bus-vulcanus-bootstrap-2");
        let plans = district::store(&ctx).unwrap().plans(Some("vulcanus")).unwrap();
        let saved = &plans[out["id"].as_str().unwrap()];
        assert_eq!(saved.plan.district_id, "bus-vulcanus-bootstrap-2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_room_overflow_respects_guards_and_rolls_back_when_no_land() {
        // 1) mine=false must not overflow.
        let (ctx_nomine, dir_nomine) = setup_overflow_ctx(false, true);
        let err_nomine = plan(
            &ctx_nomine,
            "production",
            &json!({"product": "iron-gear-wheel", "district": "bus-vulcanus-bootstrap", "rate": 1.0, "mine": false, "reuse": true, "measure": false}),
        )
        .unwrap_err();
        assert!(err_nomine.to_string().contains("放不下"), "{err_nomine}");
        assert!(ctx_nomine.bus_state(Some("bus-vulcanus-bootstrap-2")).is_none());
        let _ = std::fs::remove_dir_all(&dir_nomine);

        // 2) Empty district must not overflow.
        let (ctx_empty, dir_empty) = setup_overflow_ctx(false, false);
        let err_empty = plan(
            &ctx_empty,
            "production",
            &json!({"product": "iron-gear-wheel", "district": "bus-vulcanus-bootstrap", "rate": 1.0, "mine": true, "reuse": true, "measure": false}),
        )
        .unwrap_err();
        assert!(err_empty.to_string().contains("放不下"), "{err_empty}");
        assert!(ctx_empty.bus_state(Some("bus-vulcanus-bootstrap-2")).is_none());
        let _ = std::fs::remove_dir_all(&dir_empty);

        // 3) allow_partial=true bypasses check_room and stays in original district.
        let (ctx_partial, dir_partial) = setup_overflow_ctx(false, true);
        let partial = plan(
            &ctx_partial,
            "production",
            &json!({"product": "iron-gear-wheel", "district": "bus-vulcanus-bootstrap", "rate": 1.0, "mine": true, "reuse": true, "measure": false, "allow_partial": true}),
        )
        .unwrap();
        assert_eq!(partial["district"], json!("bus-vulcanus-bootstrap"));
        assert!(partial.get("overflow_from").is_none());
        assert!(ctx_partial.bus_state(Some("bus-vulcanus-bootstrap-2")).is_none());
        let _ = std::fs::remove_dir_all(&dir_partial);

        // 4) All-lava fallback returns original room_err cleanly with no orphan district or active switch.
        let (ctx_lava, dir_lava) = setup_overflow_ctx(true, true);
        let err_lava = plan(
            &ctx_lava,
            "production",
            &json!({"product": "iron-gear-wheel", "district": "bus-vulcanus-bootstrap", "rate": 1.0, "mine": true, "reuse": true, "measure": false}),
        )
        .unwrap_err();
        assert!(err_lava.to_string().contains("放不下"), "{err_lava}");
        assert_eq!(ctx_lava.active_district_id(), "bus-vulcanus-bootstrap");
        assert!(ctx_lava.bus_state(Some("bus-vulcanus-bootstrap-2")).is_none());
        let _ = std::fs::remove_dir_all(&dir_lava);
    }

    #[test]
    fn a_platform_plan_without_room_is_refused_before_anything_is_built() {
        let (ctx, dir) = setup_overflow_ctx(false, true);
        let did = "bus-vulcanus-bootstrap";
        let owner = ctx.with_district(did);
        let mut bm = crate::geometry::bus_layout::BusManager::new(ctx.bus_state(Some(did)).unwrap(), ctx.data());
        let silo = &mut bm.state.modules[0];
        silo.kind = "silo".into();
        silo.entities = vec![crate::geometry::templates::base::Entity::new("rocket-silo", 4, silo.y, 9, 9, 0)];
        let lease = district::lease_in(&owner, did, &bm, None).unwrap();
        let edge = lease.bounds;
        let mut tx = WorldTransaction::new("seed-silo");
        tx.lease_districts.push(crate::world::DistrictLease {
            district_id: "bus-neighbour".into(), kind: "bus".into(),
            bounds: crate::core::BoxI::new(edge.x1, edge.y0, edge.x1 + 200, edge.y1),
            ports: vec![], allow_internal_traversal: true, metadata: Default::default(),
        });
        district::bus_delta(&owner, &bm, lease, &mut tx).unwrap();
        let store = district::store(&owner).unwrap();
        store.commit(&tx, Some("vulcanus")).unwrap();

        let err = plan(&ctx, "platform", &json!({"layout": "basic"})).unwrap_err().to_string();
        assert!(err.contains("放不下") && err.contains("发射井"), "{err}");
        assert!(!err.contains("allow_partial"), "{err}");
        assert!(store.plans(Some("vulcanus")).unwrap().is_empty());
        assert!(ctx.bus_state(Some("bus-vulcanus-bootstrap-2")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gleba_rocket_part_uses_bacteria_ore_and_electric_furnaces_without_mining() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut compiler = Compiler {
            data,
            tech: Arc::new(TechState::everything()),
            bus: None,
            plan: Plan::new("p-gleba-silo", "rocket-part", 0.1),
            tier: Tiers::default(),
            available: IndexMap::new(),
            mine: true,
            modules: "none".into(),
            meters: false,
            beacons: false,
            assembler: "assembling-machine-2".into(),
            furnace: "electric-furnace".into(),
            surface: "gleba".into(),
            recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(),
            instant_research: false,
            has_landing_pad: true,
        };
        compiler.production("rocket-part", 0.1, true).unwrap();
        compiler.reconnect_farm_seeds();
        compiler.finish_chemistry("rocket-part").unwrap();
        assert!(
            compiler.plan.steps.iter().any(|s| s.kind == "sa_bacteria_ore" && s.outputs.contains_key("iron-ore")),
            "Gleba rocket-part must produce iron-ore via sa_bacteria_ore"
        );
        assert!(
            compiler.plan.steps.iter().any(|s| s.kind == "sa_bacteria_ore" && s.outputs.contains_key("copper-ore")),
            "Gleba rocket-part must produce copper-ore via sa_bacteria_ore"
        );
        assert!(
            !compiler.plan.steps.iter().any(|s| s.kind == "mining"),
            "Gleba rocket-part must never emit mining steps for non-existent iron/copper/coal ore patches: {:?}",
            compiler.plan.steps.iter().filter(|s| s.kind == "mining" || s.kind == "raw_lane").map(|s| (&s.id, &s.kind, &s.outputs, &s.params)).collect::<Vec<_>>()
        );
        let smelters: Vec<_> = compiler.plan.steps.iter().filter(|s| s.kind == "smelting").collect();
        assert!(!smelters.is_empty(), "Gleba rocket-part should smelt bacteria ore into plates");
        for sm in smelters {
            assert_eq!(sm.params.get("bus_inputs"), Some(&json!(true)), "Gleba smelter {} must take ore from bus", sm.id);
        }
    }
}

#[cfg(test)]
mod furnace_default_tests {
    use super::*;
    use crate::core::Settings;
    use std::sync::RwLock;

    struct BudgetBridge(Json);

    impl crate::core::Bridge for BudgetBridge {
        fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
            Ok(if cmd == "power_budget" { self.0.clone() } else { json!({}) })
        }
    }

    fn with_budget(budget: Json) -> LogisticsContext {
        let settings = Arc::new(RwLock::new(Settings::default()));
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(), Arc::new(BudgetBridge(budget)),
            Some(crate::rules::gamedata::bundled_space_age()), Some(TechState::everything()),
        ));
        LogisticsContext::new(settings, perception, None, None, None)
    }

    fn steam(use_w: f64) -> Json {
        json!({"use_w": use_w, "boilers": 20, "generators": {"steam-engine": {"n": 40, "w": 36e6}}})
    }

    #[test]
    fn researched_electric_furnaces_replace_burners_while_spare_power_runs_them() {
        let data = crate::rules::gamedata::bundled_space_age();
        let tech = TechState::everything();
        let roomy = with_budget(steam(1e6));
        let pick = |ctx: &LogisticsContext, tech: &TechState, goal: &str, spec: Json| {
            default_electric_furnace(ctx, tech, &data, "nauvis", goal, "iron-plate", 5.0, &spec)
        };
        assert_eq!(pick(&roomy, &tech, "production", json!({})), Ok(true));
        assert_eq!(pick(&roomy, &tech, "smelting", json!({"furnace": "auto"})), Ok(true));
        assert_eq!(pick(&roomy, &tech, "research", json!({})), Ok(true));
        // A furnace the caller names, or a goal that smelts nothing, is left alone.
        assert_eq!(pick(&roomy, &tech, "production", json!({"furnace": "steel-furnace"})), Ok(false));
        assert_eq!(pick(&roomy, &tech, "power", json!({})), Ok(false));
        // Not researched yet.
        assert_eq!(pick(&roomy, &TechState::default(), "production", json!({})), Ok(false));
        // Eight furnaces need about 1.4 MW; 0.7 MW spare keeps the burner furnace and says why.
        let tight = with_budget(steam(33.5e6));
        let why = pick(&tight, &tech, "production", json!({})).unwrap_err();
        assert!(why.contains("steel-furnace"), "{why}");
        // No reading of the grid: keep the burner furnace without a warning.
        assert_eq!(pick(&with_budget(json!({})), &tech, "production", json!({})), Ok(false));
    }

    #[test]
    fn a_compiled_plan_whose_electric_furnaces_outgrow_spare_power_says_so() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut plan = Plan::new("p1", "iron-plate", 30.0);
        let mut furnaces = crate::world::PlanStep::new("s1-iron-plate", "smelting", "");
        furnaces.params.insert("furnace".into(), json!(ELECTRIC_FURNACE));
        furnaces.power_kw = 4_000.0;
        let mut burners = crate::world::PlanStep::new("s2-copper-plate", "smelting", "");
        burners.params.insert("furnace".into(), json!("steel-furnace"));
        burners.power_kw = 50_000.0;
        plan.steps = vec![furnaces, burners];
        // 20 boilers give 36 MW; with 0.95 headroom and 31.8 MW in use, 2.4 MW is spare.
        let why = electric_furnace_shortfall(&with_budget(steam(31.8e6)), &data, "nauvis", &plan).unwrap();
        assert!(why.contains("4.0 MW") && why.contains("'target_mw': 2"), "{why}");
        assert_eq!(electric_furnace_shortfall(&with_budget(steam(1e6)), &data, "nauvis", &plan), None);
    }
}


#[cfg(test)]
mod lab_guard_partial_spare_tests {
    use super::*;

    #[test]
    fn new_labs_fed_in_full_by_a_spare_lane_pass_even_if_old_labs_still_starve() {
        let report = analyze_research_bottleneck(
            &json!({
                "surface": "nauvis", "research": "logistics-2", "progress": 0.0,
                "labs": 6, "compatible_labs": 6, "unpowered_labs": 0, "missing_pack_labs": 6,
                "packs": {
                    "automation-science-pack": {"amount": 1, "made_per_s": 0.5, "used_per_s": 0.0, "need_per_s": 0.4, "shortfall_per_s": 0.0, "missing_labs": 0},
                    "logistic-science-pack": {"amount": 1, "made_per_s": 0.0, "used_per_s": 0.0, "need_per_s": 0.4, "shortfall_per_s": 0.4, "missing_labs": 6}
                }
            }),
            &TechState::default(),
            "nauvis",
        );
        match evaluate_research_lab_guard(&report, "logistics-2", true, 2, false, true, 0.3, false) {
            ScienceGuardDecision::Warn(msg) => assert!(msg.contains("不会空转"), "{msg}"),
            other => panic!("expected a warning, got {other:?}"),
        }
        assert!(matches!(
            evaluate_research_lab_guard(&report, "logistics-2", true, 6, false, true, 0.3, false),
            ScienceGuardDecision::Reject(_)
        ));
    }
}

#[cfg(test)]
mod direct_module_planning_tests {
    use super::*;
    use crate::geometry::bus_layout::BusManager;

    fn compile(goals: &[(&str, f64)], surface: &str, inserter: &str) -> Compiler {
        let mut compiler = Compiler {
            data: crate::rules::gamedata::bundled_space_age(), tech: Arc::new(TechState::everything()),
            bus: None, plan: Plan::new("p1", goals[0].0, goals[0].1),
            tier: Tiers { inserter: inserter.into(), ..Tiers::default() },
            available: IndexMap::new(), mine: true, modules: "none".into(),
            meters: true, beacons: false, assembler: "assembling-machine-2".into(),
            furnace: "stone-furnace".into(), surface: surface.into(), recipe_overrides: IndexMap::new(),
            exclude_recipes: Vec::new(), instant_research: false, has_landing_pad: false,
        };
        for (product, rate) in goals {
            compiler.production(product, *rate, true).unwrap();
        }
        compiler
    }

    const EARLY: &[(&str, f64)] = &[("automation-science-pack", 0.2), ("logistic-science-pack", 0.2)];

    #[test]
    fn district_plan_builds_on_a_bus_without_gear_or_cable_lanes() {
        for inserter in ["inserter", "fast-inserter"] {
            let compiler = compile(EARLY, "nauvis", inserter);
            let steps = &compiler.plan.steps;
            let direct = steps.iter().filter(|s| s.params.contains_key("feeder")).count();
            assert_eq!(direct, 4, "{:?}", steps.iter().map(|s| &s.id).collect::<Vec<_>>());
            let mut bus = BusManager::create(
                0, 0, &[], "transport-belt", 6, 4, "small-electric-pole", &IndexMap::new(),
                compiler.data.clone(), true,
            ).unwrap();
            for step in steps.iter().filter(|s| takes_bus_slot(&s.kind)) {
                for input in step.inputs.keys().filter(|i| *i != "coal") {
                    let made = steps.iter().any(|s| step.needs.contains(&s.id) && s.outputs.contains_key(input));
                    assert!(made || input.ends_with("-ore"), "{} lacks {input}", step.id);
                }
                let mut lay = production::layout(&step.kind, &json!(step.params), &compiler.data).unwrap();
                if let Some(rate) = step.params.get("_meter_rate") {
                    lay.info.insert("meter_rate".into(), rate.clone());
                }
                let added = bus.add_module(&lay, Some(&step.id), &step.kind, None)
                    .unwrap_or_else(|e| panic!("{}: {e}", step.id));
                assert!(added.report.ok(), "{}: {:?}", step.id, added.report);
                if step.params.contains_key("feeder") {
                    assert!(added.module.external.is_empty(), "{}: {:?}", step.id, added.module.external);
                    assert!(added.module.info.contains_key("meter"), "{}: {:?}", step.id, added.warnings);
                }
            }
            assert!(bus.state.lanes.iter().all(|l| l.item != "iron-gear-wheel" && l.item != "copper-cable"));
        }
    }

    #[test]
    fn a_gear_order_and_other_planets_keep_the_ordinary_modules() {
        let gears = compile(&[("iron-gear-wheel", 0.5)], "nauvis", "inserter");
        assert!(gears.plan.steps.iter().any(|s| s.outputs.contains_key("iron-gear-wheel")));
        for surface in ["vulcanus", "gleba"] {
            let plan = compile(&[("inserter", 0.2)], surface, "inserter").plan;
            assert!(plan.steps.iter().all(|s| !s.params.contains_key("feeder")), "{surface}");
        }
    }
}
