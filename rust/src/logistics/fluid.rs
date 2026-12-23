//! 流体送料：给化工产线的原油口、水口铺管线。
//!
//! - 先找已建同种流体管网（油田、抽水机管线）还有余量的，从离口最近的普通管道旁接一根支线；
//! - 没有就新开：原油按需求 ×1.2 在最近油田挑井放抽油机；水在最近岸边放抽水机；
//! - 管线由 pipe_router 寻路（长距离地下管道串，不贴别的流体网），泵旁与抽油机旁放电线杆沿管线接回电网；
//! - 施工前把“已有世界 + 新管线”整体跑流体检查，新出现问题就不建。

use super::base::{dist_f, dist_i, host_capability, is_tile_in_boxes, offshore_intake_tiles, Box4, CommitArgs, LogisticsContext};
use super::mining::{detour_bounds, is_supply_err, supply_err, FluidNet, Supplier, SupplyRec, RING};
use crate::core::utils::{as_f64, as_i64, as_str_lossy, lua_list, py_repr, py_round, py_round0, py_str_repr, py_tuple_repr, truthy, Error, Json, Map, Result, Tile};
use crate::geometry::routers::belt_router::FxSet;
use crate::geometry::routers::pipe_router::{densify, PipeRouter};
use crate::geometry::templates::base::{add, make, opposite, Entity, E, N, S, W};
use crate::geometry::templates::fluids::{check_fluids, check_sa_fluids, fluid_role, fluid_tiles, is_fluid_entity, is_sa_fluid_entity, neighbours, ptg_pairs, ptg_spans, rot, FluidReport, PIPE, PTG, PUMP, PUMPJACK_KW, PUMP_KW};
use crate::geometry::terrain_math::{is_liquid_char, is_meltable_char, planet_terrain_plan, CONCRETE_ITEM, FILL_MAX};
use crate::perception::scanner::{is_free_ch, Grid};
use crate::rules::gamedata::GameData;
use crate::rules::surface_ctx::{canonical_planet, planet_profile};
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

pub(crate) mod wells;
pub const CRUDE: &str = "crude-oil";
pub const WATER: &str = "water";
pub const WELL_FULL: f64 = 300000.0;
pub const WELL_RATE: f64 = 10.0;
pub const PUMP_WATER: f64 = 1200.0;
pub const MARGIN: f64 = 1.2;
pub const ROUTE_PAD: [i64; 3] = [24, 64, 160];
pub const ROUTE_BUDGET: [u64; 3] = [400_000, 800_000, 1_000_000];
pub const OIL_RING: f64 = 768.0;
pub const MAX_NATURAL_TEE_DIST: f64 = 480.0;
pub const MAX_FALLBACK_TEE_DIST: f64 = 768.0;
pub const TEE_GOAL_WINDOW: f64 = 96.0;
const MIN_TEE_PIPES: usize = 8;
pub const GEN_CHUNKS: i64 = 10;
pub const PUMP_SPAN: i64 = 200;
pub const FIRST_CRUDE: i64 = 160;
pub const FIRST_WATER: i64 = 200;
pub const FIRST_TEE: i64 = 60;
pub const TEE_FIRSTS: [Option<i64>; 3] = [None, Some(FIRST_TEE), Some(12)];
pub const TEE_GOALS: usize = 600;
pub const WATER_TRIES: usize = 4;
pub const CAP_SLACK: f64 = 1e-3;

type TS = FxSet<Tile>;

/// Which shores to look at, seen from the port and its bus.
#[derive(Clone, Copy)]
enum Shores {
    /// Not behind the bus; the far side only when nothing else can hold a pump.
    Near,
    /// On the port's side of this bus line.
    SameSide(i64),
    /// Behind the bus and outside the district.
    AcrossBus,
}

pub fn vent_resource_of(fluid: &str) -> Option<&'static str> {
    match fluid {
        CRUDE => Some(CRUDE),
        "sulfuric-acid" => Some("sulfuric-acid-geyser"),
        "lithium-brine" => Some("lithium-brine"),
        "fluorine" => Some("fluorine-vent"),
        _ => None,
    }
}

fn is_pipe_err(e: &Error) -> bool {
    matches!(e, Error::Named(n, _) if n == "PipeRouteError")
}

/// Length of a pipe that has to round the west or the east end of a bus.
fn around_bus(from: Tile, to: Tile, (west, east): (i64, i64)) -> i64 {
    let past = |end: i64| (from.0 - end).abs() + (to.0 - end).abs();
    past(west).min(past(east)) + (from.1 - to.1).abs()
}

#[test]
fn a_shore_near_an_end_of_the_bus_beats_one_straight_behind_it() {
    let (port, ends) = ((-514, -161), (-832, -434));
    assert_eq!(around_bus(port, (-431, -215), ends), 137);
    assert!(around_bus(port, (-431, -215), ends) < around_bus(port, (-551, -220), ends));
    assert!(around_bus((-800, -161), (-840, -215), ends) < around_bus((-800, -161), (-780, -215), ends));
}

fn water_detour(start: Tile, end: Tile, length: i64) -> bool {
    let direct = (start.0-end.0).abs() + (start.1-end.1).abs() + 1;
    length > direct + 24.max(direct / 2)
}

#[test]
fn water_detour_reconsiders_a_short_but_obstructed_crossing() {
    assert!(water_detour((22,108),(86,38),584));
    assert!(!water_detour((66,124),(155,281),250));
}

fn tile_repr(t: Tile) -> String {
    format!("({}, {})", t.0, t.1)
}

fn tiles_of(ents: &[Entity]) -> TS {
    ents.iter().flat_map(|e| e.tiles().collect::<Vec<_>>()).collect()
}

/// 方案细节（info 字典）。
#[derive(Debug, Clone, Default)]
pub struct PlanInfo {
    pub source: String,
    pub root: Option<String>,
    pub cap: Option<f64>,
    pub pumpjacks: Option<i64>,
    pub poles: i64,
    pub added_cap: Option<f64>,
    pub path: Vec<Entity>,
}

pub struct FluidSupplier<'a> {
    pub c: LogisticsContext,
    pub sup: &'a mut Supplier,
}

impl<'a> FluidSupplier<'a> {
    pub fn new(c: LogisticsContext, sup: &'a mut Supplier) -> Self {
        FluidSupplier { c, sup }
    }

    fn data(&self) -> Arc<GameData> {
        self.c.data()
    }

    pub fn world_entities(&self) -> Vec<Entity> {
        let mut v = self.sup.built_entities();
        v.extend(self.c.bus_entities(None));
        let district = self.c.active_district_id();
        let manifolds = self.c.with_snap(|snapshot| {
            let standing = snapshot.asset_ledger().standing_pipes();
            let mut out: Vec<Entity> = Vec::new();
            for record in snapshot.plans.values().filter(|p| p.plan.district_id == district) {
                for step in record.plan.steps.iter().filter(|step| step.status == "done") {
                    let Some(added) = step.params.get("_chemical_topology").and_then(|t| t["added"].as_array()) else { continue };
                    let module = format!("{}:{}", record.plan_id, step.id);
                    out.extend(added.iter().filter_map(|pipe| serde_json::from_value::<Entity>(pipe.clone()).ok())
                        .filter(|pipe| standing.contains(&(pipe.tile(), module.as_str()))));
                }
            }
            out
        }).unwrap_or_default();
        v.extend(manifolds);
        v
    }

    pub fn nets(&self, fluid: &str) -> Vec<SupplyRec> {
        self.sup.recs.values().filter(|r| r.fluid.as_ref().map(|f| f.fluid == fluid && f.root == r.id).unwrap_or(false)).cloned().collect()
    }

    /// 各模块别种流体的外部口：口外两格当成那种流体的管子，后铺的管线才不会贴上去。
    fn port_stubs(&self, fluid: &str) -> HashSet<Tile> {
        let data = self.data();
        let mut out = HashSet::new();
        let Some(st) = self.c.bus_state(None) else { return out };
        for m in st.modules.iter().chain(st.detached.iter()) {
            for p in &m.ports {
                if !m.external.contains(&p.name) || p.items.is_empty() || p.items[0] == fluid || !data.is_fluid(&p.items[0]) {
                    continue;
                }
                let o = p.outside();
                out.insert(o);
                out.insert((2 * o.0 - p.x, 2 * o.1 - p.y));
            }
        }
        out
    }

    fn module_boxes(&self) -> Vec<(i64, i64, i64, i64)> {
        let Some(st) = self.c.bus_state(None) else { return vec![] };
        st.modules.iter().chain(st.detached.iter()).map(|m| (m.x - 1, m.y - 1, m.x + m.width + 1, m.y + m.height + 1)).collect()
    }

    /// Pure helper: collect straight 1-tile exit rays out of padded module bounding boxes
    /// for any endpoint (`start` or `goal`) matching an external fluid port on `modules`.
    fn port_exit_rays(modules: &[crate::geometry::bus_layout::ModuleRec], ends: &HashSet<Tile>, fluid: &str) -> TS {
        let mut out = TS::default();
        for m in modules {
            let (bx0, by0, bx1, by1) = (m.x - 1, m.y - 1, m.x + m.width + 1, m.y + m.height + 1);
            for p in &m.ports {
                if !m.external.contains(&p.name)
                    || p.items.first().map(String::as_str) != Some(fluid)
                {
                    continue;
                }
                let start = p.outside();
                if !ends.contains(&start) {
                    continue;
                }
                let outward = if p.kind == "out" { p.d } else { opposite(p.d) };
                let mut cur = start;
                for _ in 0..16 {
                    out.insert(cur);
                    let inside = bx0 <= cur.0 && cur.0 < bx1 && by0 <= cur.1 && cur.1 < by1;
                    if !inside {
                        break;
                    }
                    cur = add(cur, outward, 1);
                }
            }
        }
        out
    }

    /// Allow recessed external fluid ports (e.g. Aquilo heat-wrapped modules whose padded
    /// bounding box extends past a fluid stub) to exit cleanly straight out of their module
    /// box. Real entities (`known`), foreign fluids, `no_ai`, and player margins stay blocked.
    fn module_port_exit_access(&self, ends: &HashSet<Tile>, fluid: &str) -> TS {
        let Some(st) = self.c.bus_state(None) else { return TS::default() };
        let mut out = Self::port_exit_rays(&st.modules, ends, fluid);
        out.extend(Self::port_exit_rays(&st.detached, ends, fluid));
        out
    }

    /// Allow an external chemical inlet to connect through its district's
    /// reserved bus margin. Live entities, other leases and protected tiles
    /// still block all pipes in this corridor.
    fn chemical_socket(&self, start: Tile, fluid: &str) -> Option<(i64, TS)> {
        let bus = self.c.bus_state(None)?;
        let port = bus.modules.iter().filter(|m| m.kind == "chemical_cell")
            .flat_map(|m| m.ports.iter().filter(|p| m.external.contains(&p.name)))
            .find(|p| p.kind == "in" && p.items.len() == 1 && p.items[0] == fluid && p.outside() == start)?;
        let outward = opposite(port.d);
        Some((outward, self.c.district_port_access(start, Some(outward))?))
    }

    fn aquilo_overlay_flags(&self) -> (bool, bool) {
        if canonical_planet(&self.c.surface()) != "aquilo" {
            return (false, false);
        }
        let tech = self.c.tech();
        let allow_meltable = tech.recipe_enabled("concrete");
        let allow_ocean = allow_meltable && tech.recipe_enabled("ice-platform");
        (allow_meltable, allow_ocean)
    }

    fn can_landfill_water(&self) -> bool {
        let planet = canonical_planet(&self.c.surface());
        matches!(planet.as_str(), "nauvis" | "gleba")
            && self.c.tech().recipe_enabled("landfill")
    }

    fn rewrite_aquilo_grid(grid: &mut Grid, allow_meltable: bool, allow_ocean: bool, allow_landfill: bool) {
        if !allow_meltable && !allow_ocean && !allow_landfill {
            return;
        }
        for cell in &mut grid.cells {
            if (allow_meltable && *cell == b'M')
                || (allow_ocean && *cell == b'I')
                || (allow_landfill && matches!(*cell, b'~' | b'W'))
            {
                *cell = b'.';
            }
        }
    }

    fn scan_grid_aquilo(&self, x0: i64, y0: i64, x1: i64, y1: i64, allow_ocean: bool) -> Result<Grid> {
        let mut g = self.c.scan_grid(x0, y0, x1, y1)?;
        let (allow_meltable, ocean_cap) = self.aquilo_overlay_flags();
        let allow_landfill = allow_ocean && self.can_landfill_water();
        Self::rewrite_aquilo_grid(&mut g, allow_meltable, allow_ocean && ocean_cap, allow_landfill);
        Ok(g)
    }

    fn aquilo_fillable_in_box(&self, bx: (i64, i64, i64, i64), allow_ocean: bool) -> Result<Option<TS>> {
        let (allow_meltable, ocean_cap) = self.aquilo_overlay_flags();
        if !allow_meltable {
            return Ok(None);
        }
        let g = self.c.scan_grid(bx.0, bx.1, bx.2, bx.3)?;
        let (_, no_ai) = self.c.zones()?;
        let margin = self.c.s_margin().max(2);
        let mut out = TS::default();
        for y in bx.1..bx.3 {
            for x in bx.0..bx.2 {
                let tile = (x, y);
                let ch = g.at(tile);
                if ch != b'M' && !(allow_ocean && ocean_cap && ch == b'I') {
                    continue;
                }
                if is_tile_in_boxes(tile, &no_ai)
                    || (-margin..=margin).any(|dx| (-margin..=margin).any(|dy| g.at((x + dx, y + dy)) == b'H'))
                {
                    continue;
                }
                out.insert(tile);
            }
        }
        Ok(Some(out))
    }

    /// Aquilo 实体模式下若预检只报 meltable/water，则为本次管线/抽油机/电杆脚下自动铺设 concrete（跨海时先铺 ice-platform 再盖 concrete）。
    fn ensure_aquilo_ground(
        &self,
        planned: &[Entity],
        mode: &str,
        label: &str,
        conflicts: &[Json],
        pf: i64,
        pre: &Json,
    ) -> Result<bool> {
        if mode != "instant" || pf <= 0 || conflicts.is_empty() {
            return Ok(false);
        }
        let (allow_meltable, allow_ocean) = self.aquilo_overlay_flags();
        let allow_landfill = self.can_landfill_water();
        if !allow_meltable && !allow_landfill {
            return Ok(false);
        }
        if pre["preflight"]["self_block"].as_i64().unwrap_or(0) != 0
            || pre["preflight"]["player_block"].as_i64().unwrap_or(0) != 0
        {
            return Ok(false);
        }
        let only_ground = conflicts.iter().all(|row| {
            matches!(row["reason"].as_str(), Some("meltable" | "water"))
                && row["name"].as_str() != Some("offshore-pump")
        });
        if !only_ground {
            return Ok(false);
        }
        let mut intake: HashSet<Tile> = HashSet::new();
        for e in planned.iter().filter(|e| e.name == "offshore-pump") {
            intake.insert(e.tile());
            intake.extend(offshore_intake_tiles(e.tile(), e.d));
        }
        let cells: Vec<Tile> = planned
            .iter()
            .filter(|e| e.name != "offshore-pump")
            .flat_map(Entity::tiles)
            .filter(|t| !intake.contains(t))
            .collect();
        if cells.is_empty() {
            return Ok(false);
        }
        let margin = self.c.s_margin().max(2);
        let x0 = cells.iter().map(|t| t.0).min().unwrap() - margin;
        let y0 = cells.iter().map(|t| t.1).min().unwrap() - margin;
        let x1 = cells.iter().map(|t| t.0).max().unwrap() + 1 + margin;
        let y1 = cells.iter().map(|t| t.1).max().unwrap() + 1 + margin;
        let g = self.c.scan_grid(x0, y0, x1, y1)?;
        let (_, no_ai) = self.c.zones()?;
        let mut tiles = BTreeMap::new();
        for tile in cells {
            let ch = g.at_char(tile);
            // On Aquilo, 'R' (vent/oil well) and 'T' (lithium-iceberg) overwrite 'M' in scan_grid
            // even though the underlying ground tile is meltable ice/snow requiring concrete.
            let mapped = if allow_meltable && (is_meltable_char(ch) || matches!(ch, 'T' | 'R')) {
                Some('M')
            } else if (allow_ocean && is_liquid_char(ch))
                || (allow_landfill && matches!(ch, '~' | 'W'))
            {
                Some(ch)
            } else {
                None
            };
            let Some(ground_ch) = mapped else {
                continue;
            };
            if is_tile_in_boxes(tile, &no_ai)
                || (-margin..=margin)
                    .any(|dx| (-margin..=margin).any(|dy| g.at((tile.0 + dx, tile.1 + dy)) == b'H'))
            {
                return Ok(false);
            }
            tiles.insert(tile, ground_ch);
        }
        if tiles.is_empty() || tiles.len() as i64 > FILL_MAX {
            return Ok(false);
        }
        let surface = self.c.surface();
        let plan = planet_terrain_plan(&surface, &tiles, &[], CONCRETE_ITEM, false)?;
        let tech = self.c.tech();
        if plan["bom"].as_object().is_none_or(|bom| bom.keys().any(|item| !tech.recipe_enabled(item))) {
            return Ok(false);
        }
        let agent = self.c.settings().agent_id;
        let mut filled = false;
        for stage in lua_list(&plan["stages"]) {
            let mut payload = stage.clone();
            payload["mode"] = json!("instant");
            payload["surface"] = json!(surface);
            payload["agent"] = json!(agent);
            payload["request_id"] = json!(format!("{label}:aquilo-ground"));
            let res = self.c.bridge().call("terraform", payload)?;
            if ["tiles", "overlay_done"]
                .iter()
                .any(|k| res[*k].as_u64().is_some_and(|n| n > 0))
            {
                filled = true;
            }
        }
        Ok(filled)
    }

    fn router<'d>(&self, data: &'d GameData, fluid: &str, bx: (i64, i64, i64, i64), world: &[Entity], planned: &[Entity], avoid: &TS, ends: &HashSet<Tile>, access: Option<&TS>, allow_ocean: bool) -> Result<PipeRouter<'d>> {
        let (x0, y0, x1, y1) = bx;
        let g = self.scan_grid_aquilo(x0, y0, x1, y1, allow_ocean)?;
        let mut blocked = g.blocked_tiles(self.c.s_margin(), None);
        blocked.extend(self.sup.forbidden_with_access(bx, false, false, true, access)?);
        blocked.extend(avoid.iter().copied());
        let all: Vec<Entity> = world.iter().chain(planned.iter()).cloned().collect();
        let mut known: TS = tiles_of(&all);
        if let Some(non_fluid) = self.c.with_snap(|snap| {
            snap.assets.assets.values()
                .filter(|a| !is_sa_fluid_entity(&a.name))
                .flat_map(|a| (a.x..a.x + a.w).flat_map(move |ax| (a.y..a.y + a.h).map(move |ay| (ax, ay))))
                .collect::<Vec<_>>()
        }) {
            known.extend(non_fluid);
        }
        blocked.extend(known.iter().copied());
        if allow_ocean {
            for e in all.iter().filter(|e| e.name == "offshore-pump") {
                blocked.extend(offshore_intake_tiles(e.tile(), e.d));
            }
        }
        for (bx0, by0, bx1, by1) in self.module_boxes() {
            if bx0 < x1 && x0 < bx1 && by0 < y1 && y0 < by1 {
                for x in bx0.max(x0)..bx1.min(x1) {
                    for y in by0.max(y0)..by1.min(y1) {
                        if !ends.contains(&(x, y)) && access.is_none_or(|access| !access.contains(&(x, y))) {
                            blocked.insert((x, y));
                        }
                    }
                }
            }
        }
        let (_, mut foreign) = fluid_tiles(&all, Some(fluid));
        // A registered underground end can only mix at its exposed face.
        // Its full footprint remains blocked, and span checks still protect the buried line.
        let mut underground_faces = Vec::new();
        for pipe in all.iter().filter(|e| e.name == PTG) {
            if foreign.remove(&pipe.tile()) {
                underground_faces.push(add(pipe.tile(), pipe.d, 1));
            }
        }
        foreign.extend(self.port_stubs(fluid));
        let visible_belts = g.belt_tiles(data);
        for y in y0..y1 {
            for x in x0..x1 {
                if g.at((x, y)) == b'A' && !known.contains(&(x, y)) && !visible_belts.contains(&(x, y)) {
                    foreign.insert((x, y));
                }
            }
        }
        let allp: Vec<Entity> = all.iter().filter(|e| e.name == PTG).cloned().collect();
        let ptg_tiles: HashMap<Tile, i64> = allp.iter().map(|e| (e.tile(), if e.d == 4 || e.d == 12 { 0 } else { 1 })).collect();
        let near: FxSet<Tile> = neighbours(&foreign).into_iter().chain(underground_faces).collect();
        let mut router = PipeRouter::new(data, fluid, (x0, y0, x1 - 1, y1 - 1), blocked, near, &ptg_spans(&allp), ptg_tiles);
        router.set_underground_barriers(g.underground_barriers());
        if canonical_planet(&self.c.surface()) == "aquilo" {
            router.set_prefer_surface(true);
        }
        Ok(router)
    }

    fn route(&self, fluid: &str, start: Tile, goals: &HashSet<Tile>, world: &[Entity], planned: &[Entity], avoid: &TS, first: Option<i64>) -> Result<Vec<Entity>> {
        self.route_oriented(fluid, start, goals, world, planned, avoid, first, false)
    }

    fn route_branch(&self, fluid: &str, start: Tile, goals: &HashSet<Tile>, world: &[Entity], planned: &[Entity], avoid: &TS) -> Result<Vec<Entity>> {
        self.route_oriented(fluid, start, goals, world, planned, avoid, Some(FIRST_CRUDE), true)
    }

    #[allow(clippy::too_many_arguments)]
    fn route_oriented(&self, fluid: &str, start: Tile, goals: &HashSet<Tile>, world: &[Entity], planned: &[Entity], avoid: &TS, first: Option<i64>, branch_from_source: bool) -> Result<Vec<Entity>> {
        super::reserve::route(&self.c,avoid,|av, bypass| self.route_oriented_inner(fluid,start,goals,world,planned,av,first,branch_from_source,bypass))
    }

    #[allow(clippy::too_many_arguments)]
    fn route_oriented_inner(&self, fluid: &str, start: Tile, goals: &HashSet<Tile>, world: &[Entity], planned: &[Entity], avoid: &TS, first: Option<i64>, branch_from_source: bool, bypass: Option<(i64, &[crate::core::BoxI])>) -> Result<Vec<Entity>> {
        let pts: Vec<Tile> = std::iter::once(start).chain(goals.iter().copied()).collect();
        let occ: HashSet<Tile> = world.iter().chain(planned.iter()).filter(|e| is_sa_fluid_entity(&e.name)).flat_map(|e| e.tiles().collect::<Vec<_>>()).collect();
        let back: Vec<i64> = [N, E, S, W].into_iter().filter(|d| occ.contains(&add(start, opposite(*d), 1))).collect();
        let socket = self.chemical_socket(start, fluid);
        let start_d = socket.as_ref().map(|(direction, _)| *direction)
            .or_else(|| (back.len() == 1).then(|| back[0]));
        let mut err = String::new();
        let (mnx, mxx) = (pts.iter().map(|p| p.0).min().unwrap(), pts.iter().map(|p| p.0).max().unwrap());
        let (mny, mxy) = (pts.iter().map(|p| p.1).min().unwrap(), pts.iter().map(|p| p.1).max().unwrap());
        let mut bb: Vec<((i64, i64, i64, i64), u64)> = ROUTE_PAD.iter().zip(ROUTE_BUDGET.iter()).map(|(&pad, &b)| ((mnx - pad, mny - pad, mxx + pad + 1, mxy + pad + 1), b)).collect();
        let wide = detour_bounds(bb.last().unwrap().0, (mnx, mny), (mxx, mxy), &self.sup.keepout());
        if wide != bb.last().unwrap().0 {
            bb.push((wide, *ROUTE_BUDGET.last().unwrap()));
        }
        if let Some((length, hit)) = bypass {
            let bounds = super::reserve::bypass_bounds((mnx, mny), (mxx, mxy), length, hit);
            bb.push((bounds, super::reserve::bypass_budget(bounds, *ROUTE_BUDGET.last().unwrap())));
        }
        let ends: HashSet<Tile> = pts.iter().copied().collect();
        let mut combined_access = self.module_port_exit_access(&ends, fluid);
        if let Some((_, ref sock_access)) = socket {
            combined_access.extend(sock_access.iter().copied());
        }
        let access_ref = (!combined_access.is_empty()).then_some(&combined_access);
        let data = self.data();
        let ocean_modes: &[bool] = if self.aquilo_overlay_flags().1 || self.can_landfill_water() {
            &[false, true]
        } else {
            &[false]
        };
        for &allow_ocean in ocean_modes {
            for &(bx, budget) in &bb {
                let mut extra = TS::default();
                for _ in 0..6 {
                    let mut av = avoid.clone();
                    av.extend(extra.iter().copied());
                    let _tg = crate::core::timing::stage("pipe_route");
                    let mut router = self.router(&data, fluid, bx, world, planned, &av, &ends, access_ref, allow_ocean)?;
                    let path = match router.route_with_socket(start, goals, budget, start_d, socket.is_some()) {
                        Ok(p) => p,
                        Err(e) if is_pipe_err(&e) => {
                            err = e.to_string();
                            break;
                        }
                        Err(e) => return Err(e),
                    };
                    let bad = Self::self_issues(&path);
                    if bad.is_empty() {
                        let reversed: Vec<Entity> = if branch_from_source {
                            path.iter().rev().cloned().collect()
                        } else {
                            path.clone()
                        };
                        match router.with_pumps(&reversed, first, PUMP_SPAN) {
                            Ok(p) => {
                                return Ok(if branch_from_source {
                                    p.into_iter().rev().collect()
                                } else {
                                    p
                                });
                            }
                            Err(e) if is_pipe_err(&e) => {
                                err = e.to_string();
                                break;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    extra.extend(bad);
                }
            }
        }
        Err(supply_err(format!("{} 管线 {} 找不到路线：{}", fluid, tile_repr(start), err.chars().take(160).collect::<String>())))
    }

    /// 当前表面能否用 offshore-pump 直接抽取该流体。
    pub fn is_offshore_fluid(&self, fluid: &str) -> bool {
        planet_profile(&self.c.surface()).offshore_fluid.as_deref() == Some(fluid)
    }

    /// 当前表面能否用抽油机采集该流体喷口，返回资源名。
    pub fn vent_resource(&self, fluid: &str) -> Option<String> {
        if fluid == CRUDE {
            return Some(CRUDE.into());
        }
        if fluid == "sulfuric-acid" {
            return if planet_profile(&self.c.surface()).name == "vulcanus" { Some("sulfuric-acid-geyser".into()) } else { None };
        }
        vent_resource_of(fluid).map(String::from)
    }

    fn check_fluid_net(&self, ents: &[Entity], fed: bool) -> FluidReport {
        let data = self.data();
        let sa_present = ents.iter().any(|e| is_sa_fluid_entity(&e.name) && !is_fluid_entity(&e.name));
        if sa_present {
            let v: Vec<Entity> = ents.iter().filter(|e| is_sa_fluid_entity(&e.name)).cloned().collect();
            return check_sa_fluids(&v, &data, fed);
        }
        let v: Vec<Entity> = ents.iter().filter(|e| is_fluid_entity(&e.name)).cloned().collect();
        check_fluids(&v, &data, fed)
    }

    fn extent_issues(&self, world: &[Entity], path: &[Entity]) -> Vec<String> {
        let before = self.check_fluid_net(world, false);
        let all: Vec<Entity> = world.iter().chain(path.iter()).cloned().collect();
        wells::added_extent(&before, &self.check_fluid_net(&all, false))
    }

    /// 路线自己和自己打架：同一格两个实体、地下管道配错。返回要封掉的格子。
    fn self_issues(path: &[Entity]) -> HashSet<Tile> {
        let mut seen: HashSet<Tile> = HashSet::new();
        let mut bad = HashSet::new();
        for e in path {
            if !seen.insert(e.tile()) {
                bad.insert(e.tile());
            }
        }
        let (_, issues) = ptg_pairs(path);
        bad.extend(issues.iter().filter_map(|i| i.at));
        bad
    }

    // ---- 油田 / 气泉 / 卤水喷口 ----

    fn sort_dedup_clusters(found: Vec<Json>, near: Tile, seen: &mut HashSet<Vec<i64>>) -> Vec<Json> {
        let mut out: Vec<(f64, Json)> = Vec::new();
        for cl in found {
            let key: Vec<i64> = lua_list(cl.get("box").unwrap_or(&Value::Null))
                .iter()
                .map(|v| as_f64(v).unwrap_or(0.0) as i64)
                .collect();
            if !seen.insert(key) {
                continue;
            }
            let c = cl.get("center").cloned().unwrap_or(Value::Null);
            let d = dist_f(
                (c.get("x").and_then(as_f64).unwrap_or(0.0), c.get("y").and_then(as_f64).unwrap_or(0.0)),
                (near.0 as f64, near.1 as f64),
            );
            let mut m = cl.as_object().cloned().unwrap_or_default();
            m.insert("dist".into(), json!(d));
            out.push((d, Value::Object(m)));
        }
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        out.into_iter().map(|(_, v)| v).collect()
    }

    fn outer_oil_clusters(&self, near: Tile, resource: &str) -> Result<Vec<Json>> {
        let mut found = Vec::new();
        for k in 0..8 {
            let a = k as f64 * std::f64::consts::PI / 4.0;
            let p = (
                py_round0(near.0 as f64 + OIL_RING * a.cos()),
                py_round0(near.1 as f64 + OIL_RING * a.sin()),
            );
            found.extend(self.sup.clusters(resource, p, 512)?);
        }
        Ok(found)
    }

    /// 流体井簇，按离 near 的直线距离排序。近处没有就在外圈 8 点再扫。
    pub fn oil_clusters(&self, near: Tile, resource: &str) -> Result<Vec<Json>> {
        let mut found = self.sup.clusters(resource, near, 512)?;
        if found.is_empty() {
            found.extend(self.outer_oil_clusters(near, resource)?);
        }
        let mut seen: HashSet<Vec<i64>> = HashSet::new();
        Ok(Self::sort_dedup_clusters(found, near, &mut seen))
    }

    fn well_walls(&self) -> Result<Vec<(i64, i64, i64, i64)>> {
        let mut walls = self.sup.keepout();
        let (_, no_ai) = self.c.zones()?;
        walls.extend(no_ai.iter().map(|b| (b.0.floor() as i64, b.1.floor() as i64, b.2.ceil() as i64, b.3.ceil() as i64)));
        Ok(walls)
    }

    /// 离 near 最近、有能用流体井的 3 片井田里的井（抽油机 3x3 落在禁区里的井不要）。
    pub fn wells(&self, near: Tile, resource: &str) -> Result<Vec<(i64, i64, f64)>> {
        let mut out = self.wells_inner(near, resource)?;
        if out.is_empty() {
            let r = self.c.bridge().call("generate_chunks", json!({"center": {"x": near.0, "y": near.1}, "chunks": GEN_CHUNKS, "surface": self.c.surface()}))?;
            if r.get("missing").filter(|v| truthy(v)).and_then(as_i64).unwrap_or(0) > 0 {
                out = self.wells_inner(near, resource)?;
            }
        }
        Ok(out)
    }

    fn hazard_info(&self, target: Tile, radius: f64) -> (f64, Vec<(f64, f64)>, Vec<Box4>) {
        let clear = self.c.s.read().unwrap().nest_clear as f64;
        let nests = if clear > 0.0 { self.sup.enemy_nests(target, radius + clear + 64.0) } else { vec![] };
        let mut demo = Vec::new();
        if canonical_planet(&self.c.surface()) == "vulcanus" {
            demo = self.c.demolisher_boxes(Some((target.0 as f64, target.1 as f64)), radius + 128.0);
        }
        (clear, nests, demo)
    }

    /// (是否安全, 到最近虫巢的距离)：在毁灭者危险框内或离虫巢不到 clear 都算不安全。
    fn point_safe(x: f64, y: f64, clear: f64, nests: &[(f64, f64)], demo: &[Box4], pad: f64) -> (bool, f64) {
        let in_demo = demo.iter().any(|d| x + pad >= d.0 - 16.0 && x - pad <= d.2 + 16.0 && y + pad >= d.1 - 16.0 && y - pad <= d.3 + 16.0);
        let nd = nests.iter().map(|&(nx, ny)| (x - nx).hypot(y - ny)).fold(f64::INFINITY, f64::min);
        (!in_demo && nd >= clear, nd)
    }

    fn wells_inner(&self, near: Tile, resource: &str) -> Result<Vec<(i64, i64, f64)>> {
        self.collect_wells(near, resource, false)
    }

    fn collect_wells(&self, near: Tile, resource: &str, wide: bool) -> Result<Vec<(i64,i64,f64)>> {
        let walls = self.well_walls()?;
        let clear = self.c.s.read().unwrap().nest_clear as f64;
        let max_clusters = if wide { 16 } else if clear > 0.0 { 6 } else { 3 };
        let ok = |x: i64, y: i64| !walls.iter().any(|b| b.0 <= x + 1 && x - 1 < b.2 && b.1 <= y + 1 && y - 1 < b.3);
        let mut out = Vec::new();
        let mut seen: HashSet<Tile> = HashSet::new();
        let mut seen_keys: HashSet<Vec<i64>> = HashSet::new();
        let mut used = 0;
        let mut collect = |clusters: Vec<Json>, used: &mut usize, out: &mut Vec<(i64, i64, f64)>| -> Result<()> {
            for cl in clusters {
                if *used >= max_clusters {
                    break;
                }
                let b: Vec<i64> = lua_list(cl.get("box").unwrap_or(&Value::Null))
                    .iter()
                    .map(|v| as_f64(v).unwrap_or(0.0) as i64)
                    .collect();
                let r = self.c.bridge().call(
                    "resource_entities",
                    json!({"area": [[b[0] - 4, b[1] - 4], [b[2] + 4, b[3] + 4]], "name": resource, "surface": self.c.surface()}),
                )?;
                let mut got = 0;
                for w in lua_list(r.get("entities").unwrap_or(&Value::Null)) {
                    let (x, y) = (
                        w.get("x").and_then(as_f64).unwrap_or(0.0).floor() as i64,
                        w.get("y").and_then(as_f64).unwrap_or(0.0).floor() as i64,
                    );
                    if seen.contains(&(x, y)) || !ok(x, y) {
                        continue;
                    }
                    seen.insert((x, y));
                    out.push((x, y, w.get("amount").and_then(as_f64).unwrap_or(0.0)));
                    got += 1;
                }
                if got > 0 {
                    *used += 1;
                }
            }
            Ok(())
        };
        let inner = Self::sort_dedup_clusters(self.sup.clusters(resource, near, if wide {768} else {512})?, near, &mut seen_keys);
        collect(inner, &mut used, &mut out)?;
        // Expand to the outer ring when inner clusters are inside keepout or fewer than
        // max_clusters usable fields exist nearby.
        if used < max_clusters {
            let outer = Self::sort_dedup_clusters(self.outer_oil_clusters(near, resource)?, near, &mut seen_keys);
            collect(outer, &mut used, &mut out)?;
        }
        Ok(out)
    }

    /// 挑流体井放抽油机：[(抽油机, 出口格, 产量)], 总产量。安全井优先、离口近优先。
    pub fn pick_pumpjacks(&self, target: Tile, need: f64, avoid: &TS, fluid: &str, resource: &str) -> Result<(Vec<(Entity, Tile, f64)>, f64)> {
        self.pick_wells(target, need, avoid, fluid, resource, None, &[], &[])
    }

    /// New wells in a plan-owned zone never fall back to an unsafe deposit.
    pub(crate) fn pick_leased_crude_wells(&self, target: Tile, need: f64, lease: crate::core::BoxI) -> Result<(Vec<(Entity, Tile, f64)>, f64)> {
        self.pick_wells(target, need, &TS::default(), CRUDE, CRUDE, Some(lease), &[], &[])
    }


    /// Deterministic nearest safe freshwater source for one plan-owned site.
    /// Terrain is already generated; never acquire a separate lease or claim
    /// a shared pump through this construction job.
    pub(crate) fn pick_leased_water(
        &self, targets: &[Tile], need: f64, lease: crate::core::BoxI, mode: &str,
    ) -> Result<(Entity, Tile)> {
        if targets.is_empty() || !need.is_finite() || !(0.0 < need && need <= PUMP_WATER)
            || !self.is_offshore_fluid(WATER)
        {
            return Err(supply_err("unsupported local freshwater demand"));
        }
        let around = |axis: usize, low: bool| {
            let mut values: Vec<_> = targets.iter().map(|p| if axis == 0 { p.0 } else { p.1 }).collect();
            values.sort_unstable();
            if values[values.len() - 1] - values[0] > 188 {
                let middle = values[values.len() / 2];
                if low { middle - 94 } else { middle + 95 }
            } else if low {
                values[values.len() - 1] - 94
            } else {
                values[0] + 95
            }
        };
        let (x0,y0,x1,y1) = (lease.x0.max(around(0,true)),lease.y0.max(around(1,true)),
                             lease.x1.min(around(0,false)),lease.y1.min(around(1,false)));
        if x0 >= x1 || y0 >= y1 { return Err(supply_err("water terminals exceed local window")); }
        let grid = self.c.scan_grid(x0-1,y0-1,x1+1,y1+1)?;
        let blocked = grid.blocked_tiles(self.c.s_margin(),None);
        let forbid = self.sup.forbidden_tiles((x0,y0,x1,y1),true,false,true)?;
        let target = ((x0 + x1) / 2, (y0 + y1) / 2);
        let (clear,nests,demo) = self.hazard_info(target,256.0);
        let mut sites = Vec::new();
        for y in y0..y1 {
            for x in x0..x1 {
                let t = (x,y);
                let free = |p: Tile| lease.contains_tile(p) && x0 <= p.0 && p.0 < x1 && y0 <= p.1 && p.1 < y1
                    && is_free_ch(grid.at(p)) && !blocked.contains(&p) && !forbid.contains(&p);
                if !free(t) || !Self::point_safe(x as f64,y as f64,clear,&nests,&demo,1.5).0 {
                    continue;
                }
                for d in [N,E,S,W] {
                    let outlet = add(t,opposite(d),1);
                    if !free(outlet) || !offshore_intake_tiles(t, d)
                        .iter().all(|p| lease.contains_tile(*p) && !forbid.contains(p) && matches!(grid.at(*p), b'~' | b'W'))
                    {
                        continue;
                    }
                    let distance = |p: Tile| (p.0-outlet.0).abs()+(p.1-outlet.1).abs();
                    if targets.iter().any(|&p| distance(p) < 3) { continue; }
                    let cost = targets.iter().map(|&p| distance(p)).sum::<i64>();
                    let key = (cost,y,x,d);
                    sites.push((key,outlet));
                }
            }
        }
        sites.sort_unstable_by_key(|(key, _)| *key);
        let data = self.data();
        let surface = self.c.surface();
        for ((_,y,x,d),outlet) in sites.into_iter().take(64) {
            let pump = make(&data,"offshore-pump",x,y,d)?.role(&fluid_role(WATER));
            let check = self.c.bridge().call("check_placement", json!({
                "surface":surface, "mode":mode, "entities":self.c.to_specs(std::slice::from_ref(&pump)),
            }))?;
            let verdict = &check["preflight"];
            if verdict["ok"].as_u64().unwrap_or(0) + verdict["clearable"].as_u64().unwrap_or(0) == 1
                && verdict["conflict"] == 0 && verdict["exists"] == 0
                && verdict["player_block"] == 0 && verdict["self_block"] == 0
            {
                return Ok((pump,outlet));
            }
        }
        Err(supply_err("领地内没有通过实机预检的独立取水点"))
    }

    fn pick_wells(
        &self,
        target: Tile,
        need: f64,
        avoid: &TS,
        fluid: &str,
        resource: &str,
        lease: Option<crate::core::BoxI>,
        skip_wells: &[Tile],
        skip_clusters: &[Tile],
    ) -> Result<(Vec<(Entity, Tile, f64)>, f64)> {
        let data = self.data();
        let shared = lease.is_none() && fluid == CRUDE && resource == CRUDE && canonical_planet(&self.c.surface()) == "nauvis";
        let remaining = if shared { self.demand(need) } else { need };
        let mut ws = if shared { self.survey(target)? } else { self.wells(target,resource)? };
        let policy = if resource == CRUDE && canonical_planet(&self.c.surface()) == "nauvis" {
            self.oil_policy()
        } else { wells::WellPolicy::default() };
        self.add_assigned(&policy, &mut ws)?;
        ws.retain(|&(x,y,_)| policy.permitted((x,y)));
        if !skip_wells.is_empty() || !skip_clusters.is_empty() {
            ws.retain(|&(x, y, _)| {
                !skip_wells.contains(&(x, y))
                    && (policy.assigned() || !skip_clusters
                        .iter()
                        .any(|&(cx, cy)| (x - cx).abs() <= 48 && (y - cy).abs() <= 48))
            });
        }
        if let Some(b) = lease {
            // Leave a two-tile edge for the selected rotated outlet.
            ws.retain(|&(x,y,_)| b.contains_tile((x-2,y-2)) && b.contains_tile((x+2,y+2)));
        }
        if ws.is_empty() {
            return Err(supply_err(format!("{} 格内没有能放抽油机的 {} 井（禁区外）", OIL_RING as i64 + 512, resource)));
        }
        let tf = (target.0 as f64, target.1 as f64);
        let max_d = ws.iter().map(|w| dist_f((w.0 as f64, w.1 as f64), tf)).fold(f64::NEG_INFINITY, f64::max);
        let (clear, nests, demo) = self.hazard_info(target, 256f64.max(max_d));
        let mut safe: Vec<(i64, i64, f64)> = Vec::new();
        let mut unsafe_: Vec<(f64, (i64, i64, f64))> = Vec::new();
        for w in &ws {
            let (okh, nd) = Self::point_safe(w.0 as f64, w.1 as f64, clear, &nests, &demo, 1.5);
            if okh {
                safe.push(*w);
            } else {
                unsafe_.push((nd, *w));
            }
        }
        let wd = |w: &(i64, i64, f64)| dist_f((w.0 as f64, w.1 as f64), tf);
        safe.sort_by(|a, b| wd(a).total_cmp(&wd(b)));
        unsafe_.sort_by(|a, b| (-a.0).total_cmp(&-b.0).then(wd(&a.1).total_cmp(&wd(&b.1))));
        let mut taken: HashSet<Tile> = HashSet::new();
        let mut outs: HashSet<Tile> = HashSet::new();
        let mut chosen: Vec<(Entity, Tile, f64)> = Vec::new();
        let mut total = 0.0;
        let try_batch = |batch: &[(i64, i64, f64)], taken: &mut HashSet<Tile>, outs: &mut HashSet<Tile>, chosen: &mut Vec<(Entity, Tile, f64)>, total: &mut f64| -> Result<()> {
            if batch.is_empty() || *total >= need - 1e-9 {
                return Ok(());
            }
            let sub = if shared { batch } else { &batch[..batch.len().min(40)] };
            let mut fields = vec![];
            let missing = need - *total;
            for group in group_wells_by_proximity(sub, 64) {
                if *total >= need - 1e-9 {
                    break;
                }
                let mut field = vec![];
                let xs: Vec<i64> = group.iter().map(|w| w.0).collect();
                let ys: Vec<i64> = group.iter().map(|w| w.1).collect();
                let bx = (xs.iter().min().unwrap() - 6, ys.iter().min().unwrap() - 6, xs.iter().max().unwrap() + 7, ys.iter().max().unwrap() + 7);
                let g = self.scan_grid_aquilo(bx.0, bx.1, bx.2, bx.3, false)?;
                let mut bad = g.blocked_tiles(self.c.s_margin(), None);
                bad.extend(self.sup.forbidden_tiles(bx, true, false, true)?);
                bad.extend(avoid.iter().copied());
                for w in &group {
                    let (cx, cy) = (w.0, w.1);
                    let foot: Vec<Tile> = (-1..=1).flat_map(|dx| (-1..=1).map(move |dy| (cx + dx, cy + dy))).collect();
                    if foot.iter().any(|t| taken.contains(t) || outs.contains(t) || bad.contains(t)) {
                        continue;
                    }
                    let mut best: Option<(f64, i64, Tile)> = None;
                    for d in [0, 4, 8, 12] {
                        let (ox, oy) = rot((1, -2), d);
                        let o = (cx + ox, cy + oy);
                        if bad.contains(&o) || taken.contains(&o) || outs.contains(&o) || foot.contains(&o) {
                            continue;
                        }
                        let score = dist_i(o, target);
                        if best.map(|b| score < b.0).unwrap_or(true) {
                            best = Some((score, d, o));
                        }
                    }
                    let Some((_, d, o)) = best else { continue };
                    let y = well_capacity(w.2);
                    let pump = (make(&data, "pumpjack", cx - 1, cy - 1, d)?.role(&fluid_role(fluid)), o, y);
                    if shared { field.push(pump); } else { chosen.push(pump); *total += y; }
                    taken.extend(foot);
                    outs.insert(o);
                    if *total >= need - 1e-9 {
                        break;
                    }
                }
                if !field.is_empty() { fields.push(field); }
            }
            if shared {
                let (pumps, capacity) = wells::select(fields, target, missing, remaining - *total);
                chosen.extend(pumps);
                *total += capacity;
            }
            Ok(())
        };
        // Reserve the assigned field first. Only the shortage after terrain,
        // existing pumps, unreachable outlets and earlier attempts may spill over.
        let (primary, other) = policy.batches(safe);
        let (risk_primary, risk_other) = policy.batches(unsafe_.into_iter().map(|v| v.1).collect());
        for (batch, risky) in [(&primary, false), (&risk_primary, true), (&other, false), (&risk_other, true)] {
            if total + 1e-9 >= need { break; }
            if risky && lease.is_some() { continue; }
            try_batch(batch, &mut taken, &mut outs, &mut chosen, &mut total)?;
        }
        if chosen.is_empty() {
            return Err(supply_err(format!("{} 井上放不下抽油机（地形或建筑挡着）", resource)));
        }
        Ok((chosen, total))
    }

    // ---- 近海流体 ----

    fn shores_in_radius(&self, target: Tile, fluid: &str, radius: i64) -> Result<(Vec<Json>, Vec<Json>)> {
        let pos = |sh: &Json| (sh["pos"]["x"].as_f64().unwrap_or(0.0), sh["pos"]["y"].as_f64().unwrap_or(0.0));
        let limit = if radius <= 64 { 40 } else { 64 };
        let shores: Vec<Json> = if fluid == WATER {
            let raw = self.c.bridge().call("scan_water", json!({"center": {"x": target.0, "y": target.1}, "radius": radius, "limit": limit, "surface": self.c.surface()}))?;
            lua_list(raw.get("shores").unwrap_or(&Value::Null)).to_vec()
        } else {
            let raw = self.c.bridge().call("scan_fluid_shores", json!({"center": {"x": target.0, "y": target.1}, "radius": radius, "limit": limit, "fluid": fluid, "surface": self.c.surface()}))?;
            lua_list(raw.get("shores").unwrap_or(&Value::Null)).iter().filter(|sh| match sh.get("fluid") {
                None | Some(Value::Null) => true,
                Some(f) => f.as_str() == Some(fluid),
            }).cloned().collect()
        };
        let near: Vec<Json> = shores.iter().filter(|sh| !self.across_bus(target, pos(sh))).cloned().collect();
        Ok((shores, near))
    }

    pub fn pump_sites(&self, target: Tile, fluid: &str) -> Result<Vec<(Entity, Tile)>> {
        self.shore_candidates(target, fluid, Shores::Near)
    }

    fn shore_candidates(&self, target: Tile, fluid: &str, shores: Shores) -> Result<Vec<(Entity, Tile)>> {
        let future=super::reserve::planned(&self.c);
        if !future.is_empty() {
            match self.shore_options(target,fluid,shores,&future) {
                Ok(sites) if !sites.is_empty()=>return Ok(sites),
                Err(e) if !is_supply_err(&e)=>return Err(e),
                _=>{}
            }
            eprintln!("取水点 {target:?} 在待建区外未找到可用岸线，允许在预留地内搜索");
        }
        self.shore_options(target,fluid,shores,&[])
    }

    fn shore_options(&self, target: Tile, fluid: &str, wanted: Shores, future:&[crate::core::BoxI]) -> Result<Vec<(Entity, Tile)>> {
        let data = self.data();
        let (_, no_ai) = self.c.zones()?;
        let (clear, nests, demo) = self.hazard_info(target, 256.0);
        let has_hazards = !nests.is_empty() || !demo.is_empty();
        let sp = |sh: &Json| (sh["pos"]["x"].as_f64().unwrap_or(0.0), sh["pos"]["y"].as_f64().unwrap_or(0.0));
        let maybe_safe = |sh: &Json| -> bool {
            if !has_hazards {
                return true;
            }
            let (sx, sy) = sp(sh);
            let in_demo = demo.iter().any(|d| sx + 12.0 >= d.0 - 16.0 && sx - 12.0 <= d.2 + 16.0 && sy + 12.0 >= d.1 - 16.0 && sy - 12.0 <= d.3 + 16.0);
            if in_demo && demo.iter().any(|d| sx - 12.0 >= d.0 - 16.0 && sx + 12.0 <= d.2 + 16.0 && sy - 12.0 >= d.1 - 16.0 && sy + 12.0 <= d.3 + 16.0) {
                return false;
            }
            let nd = nests.iter().map(|&(nx, ny)| (sx - nx).hypot(sy - ny)).fold(f64::INFINITY, f64::min);
            nd >= clear - 14.0
        };
        let own = self.c.with_snap(|snap| snap.spatial.districts.get(&self.c.active_district_id()).map(|d| d.bounds)).flatten();
        let modules = self.module_boxes();
        // A pipe to a shore behind the bus has to go around one end of what is kept clear.
        let ends = matches!(wanted, Shores::AcrossBus).then(|| {
            let boxes = self.sup.keepout();
            let kept = &boxes[..boxes.len().min(if self.c.bus_state(None).is_some() { 3 } else { 1 })];
            Some((kept.iter().map(|b| b.0).min()?, kept.iter().map(|b| b.2).max()?))
        }).flatten();
        let away = |o: Tile| ends.map_or_else(|| dist_i(o, target), |ends| around_bus(target, o, ends) as f64);
        let scan_group = |group: &[Json], require_safe: Option<bool>| -> Result<Vec<(Entity, Tile)>> {
            let mut sites: Vec<((f64, f64), Entity, Tile)> = Vec::new();
            let mut picked: Vec<Tile> = Vec::new();
            for sh in group {
                let (fx, fy) = sp(sh);
                let (sx, sy) = (fx.floor() as i64, fy.floor() as i64);
                if picked.iter().any(|q| dist_i((sx, sy), *q) < 12.0) {
                    continue;
                }
                // Stop at 6 shore bins once we already have buildable sites; if earlier bins are
                // blocked (e.g. inside a bus district), keep scanning up to 24 bins. Behind the bus
                // the nearest bins are not the best ones, so look at all 24.
                if picked.len() >= 24 || (picked.len() >= 6 && !sites.is_empty() && ends.is_none()) {
                    break;
                }
                picked.push((sx, sy));
                let g = self.scan_grid_aquilo(sx - 12, sy - 12, sx + 13, sy + 13, false)?;
                let forb = self.sup.forbidden_tiles((sx - 12, sy - 12, sx + 13, sy + 13), true, false, true)?;
                for dy in -11..12 {
                    for dx in -11..12 {
                        let p = (sx + dx, sy + dy);
                        if !is_free_ch(g.at(p)) || forb.contains(&p) || is_tile_in_boxes(p, &no_ai)
                            || future.iter().any(|b| b.expanded(1).contains_tile(p)) {
                            continue;
                        }
                        let (is_safe, nd) = Self::point_safe(p.0 as f64, p.1 as f64, clear, &nests, &demo, 1.0);
                        if require_safe == Some(true) && !is_safe {
                            continue;
                        }
                        if require_safe == Some(false) && is_safe {
                            continue;
                        }
                        for d in [0, 4, 8, 12] {
                            let o = add(p, opposite(d), 1);
                            // A pipe cannot leave the footprint of a module.
                            if LogisticsContext::pump_ok(&g, p, d) && is_free_ch(g.at(o)) && !forb.contains(&o)
                                && !modules.iter().any(|m| m.0 <= o.0 && o.0 < m.2 && m.1 <= o.1 && o.1 < m.3) {
                                let key = if is_safe { (0.0, away(o)) } else { (-nd, away(o)) };
                                sites.push((key, make(&data, "offshore-pump", p.0, p.1, d)?.role(&fluid_role(fluid)), o));
                            }
                        }
                    }
                }
            }
            sites.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            let mut out = Vec::new();
            let mut used: Vec<Tile> = Vec::new();
            for (_, e, o) in sites {
                if used.iter().any(|u| dist_i(o, *u) < 16.0) {
                    continue;
                }
                used.push(o);
                out.push((e, o));
                if out.len() >= WATER_TRIES {
                    break;
                }
            }
            Ok(out)
        };
        // Progressive shore scan (64 -> 128 -> 256): keep widening if a tighter radius only finds
        // forbidden/unbuildable shore tiles (e.g. a lake inside the active bus district) instead of
        // failing early without ever checking farther open shorelines.
        let mut last_shores: Vec<Json> = Vec::new();
        let mut last_near: Vec<Json> = Vec::new();
        for radius in [64, 128, 256] {
            // Of the shores behind the bus the nearest is seldom the one with the shortest way round.
            if ends.is_some() && radius < 128 { continue; }
            let (shores, near) = self.shores_in_radius(target, fluid, radius)?;
            let near_safe: Vec<Json> = match wanted {
                Shores::Near => near.iter().filter(|s| maybe_safe(s)).cloned().collect(),
                Shores::SameSide(y) => near.iter().filter(|s| maybe_safe(s) && (sp(s).1 >= y as f64) == (target.1 >= y)).cloned().collect(),
                Shores::AcrossBus => shores.iter().filter(|s| maybe_safe(s) && !near.contains(s)
                    && !own.is_some_and(|b| b.contains_tile((sp(s).0.floor() as i64, sp(s).1.floor() as i64)))).cloned().collect(),
            };
            let safe_near = scan_group(&near_safe, Some(true))?;
            if !safe_near.is_empty() {
                return Ok(safe_near);
            }
            if !shores.is_empty() {
                last_shores = shores;
                last_near = near;
            }
        }
        if !matches!(wanted, Shores::Near) { return Ok(vec![]); }
        if last_near.is_empty() {
            let r = self.c.bridge().call("generate_chunks", json!({"center": {"x": target.0, "y": target.1}, "chunks": GEN_CHUNKS, "surface": self.c.surface()}))?;
            if r.get("missing").filter(|v| truthy(v)).and_then(as_i64).unwrap_or(0) > 0 {
                let (s2, n2) = self.shores_in_radius(target, fluid, 256)?;
                let near_safe: Vec<Json> = n2.iter().filter(|s| maybe_safe(s)).cloned().collect();
                let safe_near = scan_group(&near_safe, Some(true))?;
                if !safe_near.is_empty() {
                    return Ok(safe_near);
                }
                if !s2.is_empty() {
                    last_shores = s2;
                    last_near = n2;
                }
            }
        }
        if last_shores.is_empty() {
            return Err(supply_err(format!("附近 256 格内没有 {} 岸线", fluid)));
        }
        let far: Vec<Json> = last_shores.iter().filter(|sh| !last_near.contains(sh)).cloned().collect();
        let far_safe: Vec<Json> = far.iter().filter(|s| maybe_safe(s)).cloned().collect();
        let mut out = scan_group(&far_safe, Some(true))?;
        if has_hazards {
            out.extend(scan_group(&last_near, Some(false))?);
            out.extend(scan_group(&far, Some(false))?);
        }
        if out.is_empty() {
            return Err(supply_err("岸边没有能放抽水机的位置"));
        }
        Ok(out)
    }

    /// a、b 是不是在当前固定边界总线领地的南北两侧，或岸线落在总线主干内部。
    fn across_bus(&self, a: Tile, b: (f64, f64)) -> bool {
        let did = self.c.active_district_id();
        let Some(lease) = self.c.with_snap(|snap| snap.spatial.districts.get(&did).cloned()).flatten() else {
            return false;
        };
        if lease.kind != "bus" {
            return false;
        }
        let bx = lease.bounds;
        let st = self.c.bus_state(None);
        let south = st.as_ref().map(|s| s.geom().slot_y()).unwrap_or(bx.y1) as f64;
        let north = st.as_ref().map(|s| s.geom().north_edge(s.rows())).unwrap_or(bx.y0) as f64;
        let (x0, x1) = ((bx.x0 - 12) as f64, (bx.x1 + 12) as f64);
        let side = |y: f64| if y < north { -1 } else if y >= south { 1 } else { 0 };
        let sa = side(a.1 as f64);
        let sb = side(b.1);
        x0 <= b.0 && b.0 <= x1 && (sa * sb < 0 || (sa != 0 && sb == 0))
    }

    pub fn route_leg(&self, fluid: &str, start: Tile, goals: &HashSet<Tile>, world: &[Entity], planned: &[Entity], avoid: &TS, first: Option<i64>) -> Result<Vec<Entity>> {
        self.route(fluid, start, goals, world, planned, avoid, first)
    }

    // ---- 主流程 ----

    fn family_pipes(&self, root: &SupplyRec, extra: &[Entity]) -> Vec<Tile> {
        self.sup
            .recs
            .values()
            .filter(|r| r.fluid.as_ref().map(|f| f.root == root.id).unwrap_or(false))
            .flat_map(|r| r.entities.iter())
            .chain(extra.iter())
            .filter(|e| e.name == PIPE)
            .map(|e| e.tile())
            .collect()
    }

    fn net_min_dist(&self, root: &SupplyRec, target: Tile) -> Option<f64> {
        let pipes = self.family_pipes(root, &[]);
        let root_tees = root.fluid.as_ref().map(|f| f.tee.as_slice()).unwrap_or(&[]);
        select_tee_goals(&pipes, root_tees, target).1
    }

    fn tee_goals(&self, root: &SupplyRec, target: Tile, extra: &[Entity]) -> HashSet<Tile> {
        let pipes = self.family_pipes(root, extra);
        let root_tees = root.fluid.as_ref().map(|f| f.tee.as_slice()).unwrap_or(&[]);
        select_tee_goals(&pipes, root_tees, target).0
    }

    /// 生产方模块建好后登记它的出口管网：cap 是设计产率，消耗方的分接支线从 at 接入。
    pub fn register_producer(&mut self, rid: &str, fluid: &str, at: Tile, cap: f64) -> Result<()> {
        if self.sup.recs.contains_key(rid) {
            return Ok(());
        }
        self.sup.recs.insert(
            rid.into(),
            SupplyRec { id: rid.into(), items: vec![fluid.into()], target: at, d: 0, entities: vec![], job: None, mines: vec![], feeds: IndexMap::new(), fluid: Some(FluidNet { fluid: fluid.into(), cap, load: 0.0, root: rid.into(), tee: vec![at] }) },
        );
        self.sup.save()
    }

    fn ring(pj: &Entity) -> Vec<Tile> {
        let own: HashSet<Tile> = pj.tiles().collect();
        let mut out: Vec<Tile> = Vec::new();
        for t in pj.tiles() {
            for off in &RING[..4] {
                let q = (t.0 + off.0, t.1 + off.1);
                if !own.contains(&q) && !out.contains(&q) {
                    out.push(q);
                }
            }
        }
        out
    }

    fn try_tee_net(
        &self,
        root: &SupplyRec,
        fluid: &str,
        target: Tile,
        rate: f64,
        reserve: f64,
        anchors: &[Tile],
        pole: &str,
        world: &[Entity],
        avoid: &TS,
        allow_expand: bool,
        vent: Option<&str>,
        errs: &mut Vec<String>,
    ) -> Result<Option<(Vec<Entity>, PlanInfo)>> {
        let net = root.fluid.clone().unwrap();
        let mut extra: Vec<Entity> = Vec::new();
        let mut added = 0.0;
        if allow_expand && net.cap - net.load < rate * (1.0 - CAP_SLACK) - CAP_SLACK {
            if vent.is_none() || !root.entities.iter().any(|e| e.name == "pumpjack") {
                errs.push(format!("{} 余量 {:.3}/s 不够（要 {:.3}/s）", root.id, net.cap - net.load, rate));
                return Ok(None);
            }
            let need = (rate + reserve - (net.cap - net.load)) * MARGIN;
            match self.more_pumpjacks(root, need, world, avoid, pole, fluid, vent.unwrap()) {
                Ok((e, a)) => {
                    extra = e;
                    added = a;
                }
                Err(ex) if is_supply_err(&ex) => {
                    errs.push(format!("{} 余量 {:.1}/s 不够，补抽油机失败：{}", root.id, net.cap - net.load, ex));
                    return Ok(None);
                }
                Err(ex) => return Err(ex),
            }
            if net.cap + added - net.load < rate * (1.0 - CAP_SLACK) - CAP_SLACK {
                errs.push(format!("{} 补了 {:.1}/s 仍不够", root.id, added));
                return Ok(None);
            }
        }
        for first in TEE_FIRSTS {
            let goals = self.tee_goals(root, target, &extra);
            if goals.is_empty() {
                continue;
            }
            // An existing fluid segment can take a passive branch when
            // the resulting extent fits. Avoid creating an unnecessary
            // electric pump in a dense or reserved part of the bus.
            let cand = match self.route_leg(fluid, target, &goals, world, &extra, avoid, first) {
                Ok(c) => c,
                Err(ex) if is_supply_err(&ex) => {
                    errs.push(ex.to_string());
                    continue;
                }
                Err(ex) => return Err(ex),
            };
            let mut ec = extra.clone();
            ec.extend(cand.iter().cloned());
            let long = self.extent_issues(world, &ec);
            if let Some(l) = long.first() {
                errs.push(format!("接 {}：{}", root.id, l));
                continue;
            }
            let mut taken = tiles_of(world);
            taken.extend(tiles_of(&ec));
            let pp = match self.pump_poles(&cand, anchors, pole, &mut taken, avoid) {
                Ok(poles) => poles,
                Err(error) if is_supply_err(&error) => {
                    errs.push(format!("接 {}：{}", root.id, error));
                    continue;
                }
                Err(error) => return Err(error),
            };
            let mut info = PlanInfo {
                source: "tee".into(),
                root: Some(root.id.clone()),
                path: cand.clone(),
                poles: (pp.len() + extra.iter().filter(|e| e.name == pole).count()) as i64,
                ..Default::default()
            };
            if added != 0.0 {
                info.added_cap = Some(added);
                info.pumpjacks = Some(extra.iter().filter(|e| e.name == "pumpjack").count() as i64);
            }
            extra.extend(cand);
            extra.extend(pp);
            return Ok(Some((extra, info)));
        }
        Ok(None)
    }

    fn plan(&self, fluid: &str, target: Tile, rate: f64, reserve: f64, anchors: &[Tile], pole: &str, world: &[Entity], avoid: &TS, allow_expand: bool) -> Result<(Vec<Entity>, PlanInfo)> {
        let data = self.data();
        let mut errs: Vec<String> = Vec::new();
        let vent = self.vent_resource(fluid);
        let has_natural_source = vent.is_some() || self.is_offshore_fluid(fluid);
        let mut ranked_nets: Vec<(f64, SupplyRec)> = self
            .nets(fluid)
            .into_iter()
            .map(|r| {
                let d = self.net_min_dist(&r, target).unwrap_or_else(|| dist_i(r.target, target));
                (d, r)
            })
            .collect();
        ranked_nets.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut fallback_nets: Vec<SupplyRec> = Vec::new();
        for (min_d, root) in ranked_nets {
            match tee_distance_band(min_d, has_natural_source) {
                TeeBand::Primary => {
                    if let Some(hit) = self.try_tee_net(
                        &root, fluid, target, rate, reserve, anchors, pole, world, avoid, allow_expand, vent.as_deref(), &mut errs,
                    )? {
                        return Ok(hit);
                    }
                }
                TeeBand::Fallback => {
                    errs.push(format!("{} 距目标 {:.0} 格，优先就近新开源点", root.id, min_d));
                    fallback_nets.push(root);
                }
                TeeBand::Skip => {
                    errs.push(format!("{} 距目标过远（{:.0} 格），跳过跨厂分接", root.id, min_d));
                }
            }
        }
        let mut natural_err: Option<Error> = None;
        if let Some(vr) = &vent {
            let mut skip_wells: Vec<Tile> = Vec::new();
            let mut skip_clusters: Vec<Tile> = Vec::new();
            let mut last_err: Option<Error> = None;
            let mut picked: Option<(Vec<(Entity, Tile, f64)>, f64, Vec<Entity>)> = None;
            for _ in 0..8 {
                let (pjs, total) = match self.pick_wells(
                    target,
                    (rate + reserve) * MARGIN,
                    avoid,
                    fluid,
                    vr,
                    None,
                    &skip_wells,
                    &skip_clusters,
                ) {
                    Ok(v) => v,
                    Err(e) if is_supply_err(&e) => {
                        last_err.get_or_insert(e);
                        break;
                    }
                    Err(e) => return Err(e),
                };
                let planned_pjs: Vec<Entity> = pjs.iter().map(|p| p.0.clone()).collect();
                let g0: HashSet<Tile> = [pjs[0].1].into_iter().collect();
                match self.route_leg(fluid, target, &g0, world, &planned_pjs, avoid, Some(FIRST_CRUDE)) {
                    Ok(main) => {
                        if fluid == CRUDE {
                            let mut joined = planned_pjs.clone();
                            joined.extend_from_slice(&main);
                            if let Some(reason) = self.extent_issues(world,&joined).into_iter().next() {
                                skip_wells.push((pjs[0].0.x+1,pjs[0].0.y+1));
                                last_err = Some(supply_err(reason));
                                continue;
                            }
                        }
                        picked = Some((pjs, total, main));
                        break;
                    }
                    Err(e) if is_supply_err(&e) => {
                        let c = (pjs[0].0.x + 1, pjs[0].0.y + 1);
                        if skip_wells
                            .iter()
                            .any(|&(ox, oy)| (c.0 - ox).abs() <= 32 && (c.1 - oy).abs() <= 32)
                        {
                            skip_clusters.push(c);
                        }
                        skip_wells.push(c);
                        last_err = Some(e);
                    }
                    Err(e) => return Err(e),
                }
            }
            if let Some((pjs, total, main)) = picked {
                let mut planned: Vec<Entity> = pjs.iter().map(|p| p.0.clone()).collect();
                planned.extend(main.iter().cloned());
                let mut branches: Vec<Vec<Entity>> = Vec::new();
                for (_pj, o, _) in pjs.iter().skip(1) {
                    let pipe_tiles: HashSet<Tile> = planned.iter().filter(|e| e.name == PIPE).map(|e| e.tile()).collect();
                    let all_t: HashSet<Tile> = planned.iter().map(|e| e.tile()).collect();
                    let goals: HashSet<Tile> = neighbours(&pipe_tiles).into_iter().filter(|t| !all_t.contains(t)).collect();
                    let br = self.route_branch(fluid, *o, &goals, world, &planned, avoid)?;
                    planned.extend(br.iter().cloned());
                    branches.push(br);
                }
                let all: Vec<Entity> = world.iter().chain(planned.iter()).cloned().collect();
                let mut taken = tiles_of(&all);
                taken.extend(avoid.iter().copied());
                let mut pj_poles: Vec<Entity> = Vec::new();
                for (pj, _, _) in &pjs {
                    let Some(spot) = Self::ring(pj).into_iter().find(|t| !taken.contains(t) && !avoid.contains(t)) else {
                        return Err(supply_err(format!("抽油机 {} 旁边放不下电线杆", tile_repr(pj.tile()))));
                    };
                    pj_poles.push(make(&data, pole, spot.0, spot.1, N)?.role("power"));
                    taken.insert(spot);
                }
                planned.extend(pj_poles.iter().cloned());
                let mut rev = main.clone();
                rev.reverse();
                let pole_fill = {
                    let pts: Vec<Tile> = rev.iter().chain(branches.iter().flatten()).map(Entity::tile)
                        .chain(pj_poles.iter().map(Entity::tile))
                        .chain(anchors.iter().copied())
                        .collect();
                    if let (Some(x0), Some(x1), Some(y0), Some(y1)) = (
                        pts.iter().map(|t| t.0).min(),
                        pts.iter().map(|t| t.0).max(),
                        pts.iter().map(|t| t.1).min(),
                        pts.iter().map(|t| t.1).max(),
                    ) {
                        self.aquilo_fillable_in_box((x0 - 16, y0 - 16, x1 + 17, y1 + 17), true)?
                    } else {
                        None
                    }
                };
                let keepout = if self.aquilo_overlay_flags().0 {
                    aquilo_pole_keepout(&all)
                } else {
                    TS::default()
                };
                let mut pole_taken = taken.clone();
                pole_taken.extend(keepout.iter().copied());
                let mut poles = match self.sup.poles_along_on_fill(&densify(&rev), &[pj_poles[0].tile()], anchors, pole, &pole_taken, pole_fill.as_ref()) {
                    Ok(ps) => ps,
                    Err(e) if is_supply_err(&e) && !keepout.is_empty() => {
                        self.sup.poles_along_on_fill(&densify(&rev), &[pj_poles[0].tile()], anchors, pole, &taken, pole_fill.as_ref())?
                    }
                    Err(e) => return Err(e),
                };
                taken.extend(poles.iter().map(|e| e.tile()));
                pole_taken.extend(poles.iter().map(|e| e.tile()));
                for (k, br) in branches.iter().enumerate() {
                    let mut near: Vec<Tile> = anchors.to_vec();
                    near.extend(poles.iter().chain(pj_poles[..k + 1].iter()).map(|e| e.tile()));
                    let ps = match self.sup.poles_along_on_fill(&densify(br), &[pj_poles[k + 1].tile()], &near, pole, &pole_taken, pole_fill.as_ref()) {
                        Ok(ps) => ps,
                        Err(e) if is_supply_err(&e) && !keepout.is_empty() => {
                            self.sup.poles_along_on_fill(&densify(br), &[pj_poles[k + 1].tile()], &near, pole, &taken, pole_fill.as_ref())?
                        }
                        Err(e) => return Err(e),
                    };
                    taken.extend(ps.iter().map(|e| e.tile()));
                    pole_taken.extend(ps.iter().map(|e| e.tile()));
                    poles.extend(ps);
                }
                let mut anc: Vec<Tile> = anchors.to_vec();
                anc.extend(poles.iter().chain(pj_poles.iter()).map(|e| e.tile()));
                let mut pp = Vec::new();
                for path in std::iter::once(&main).chain(branches.iter()) {
                    let added = self.pump_poles_on_fill(path, &anc, pole, &mut taken, avoid, pole_fill.as_ref())?;
                    anc.extend(added.iter().map(|e| e.tile()));
                    pp.extend(added);
                }
                let n_poles = (poles.len() + pj_poles.len() + pp.len()) as i64;
                planned.extend(poles);
                planned.extend(pp);
                let info = PlanInfo {
                    source: if fluid == CRUDE { "oil".into() } else { format!("vent:{}", fluid) },
                    cap: Some(total),
                    pumpjacks: Some(pjs.len() as i64),
                    path: main,
                    poles: n_poles,
                    ..Default::default()
                };
                return Ok((planned, info));
            }
            natural_err = last_err;
        }
        if self.is_offshore_fluid(fluid) {
            let mut last = String::new();
            match self.pump_sites(target, fluid) {
                Ok(sites) => {
                    let mut sites = std::collections::VecDeque::from(sites);
                    let mut best = None;
                    let mut across = true;
                    let mut compare = fluid == WATER && canonical_planet(&self.c.surface()) == "nauvis";
                    let mut tried: Vec<Tile> = Vec::new();
                    while let Some((pump, o)) = sites.pop_front() {
                        tried.push(o);
                        let goals: HashSet<Tile> = [o].into_iter().collect();
                        for first in [None, Some(FIRST_WATER)] {
                            let mut routed = false;
                            let res: Result<(Vec<Entity>, Vec<Entity>)> = (|| {
                                let path = self.route_leg(fluid, target, &goals, world, std::slice::from_ref(&pump), avoid, first)?;
                                routed = true;
                                let mut combined = vec![pump.clone()];
                                combined.extend(path.iter().cloned());
                                if let Some(issue) = self.extent_issues(world, &combined).into_iter().next() {
                                    return Err(supply_err(issue));
                                }
                                let mut taken = tiles_of(world);
                                taken.extend(tiles_of(&combined));
                                let pp = self.pump_poles(&path, anchors, pole, &mut taken, avoid)?;
                                Ok((path, pp))
                            })();
                            match res {
                                Ok((path, pp)) => {
                                    let mut out = vec![pump];
                                    out.extend(path.iter().cloned());
                                    let np = pp.len() as i64;
                                    out.extend(pp);
                                    let length = super::reserve::span(&path);
                                    let result = (out, PlanInfo { source: if fluid == WATER { "water".into() } else { format!("offshore:{}", fluid) }, cap: Some(PUMP_WATER), path, poles: np, ..Default::default() });
                                    if compare && water_detour(target, o, length) {
                                        compare = false;
                                        if let Some(bus) = self.c.bus_state(None) {
                                            for alt in self.shore_candidates(target, fluid, Shores::SameSide(bus.b))? {
                                                if !tried.contains(&alt.1) && !sites.iter().any(|p|p.1==alt.1) {
                                                    sites.push_back(alt);
                                                }
                                            }
                                        }
                                    } else if best.is_none() { return Ok(result); }
                                    if best.as_ref().is_none_or(|(n,_)| length < *n) {
                                        best = Some((length,result));
                                    }
                                    break;
                                }
                                Err(ex) if is_supply_err(&ex) => last = ex.to_string(),
                                Err(ex) => return Err(ex),
                            }
                            // Pumps are set on a finished route, so asking for them earlier
                            // repeats the whole search and cannot open a closed shore.
                            if !routed { break; }
                        }
                        // Shores on this side of the bus may all be closed in by modules.
                        if sites.is_empty() && best.is_none() && std::mem::take(&mut across) {
                            sites.extend(self.shore_candidates(target, fluid, Shores::AcrossBus)?);
                        }
                    }
                    if let Some((_,result)) = best { return Ok(result); }
                    let tail = if errs.is_empty() { String::new() } else { format!("；{}", errs.join("；")) };
                    natural_err = Some(supply_err(format!("几处 {} 岸边都铺不过来：{}{}", fluid, last, tail)));
                }
                Err(ex) if is_supply_err(&ex) => natural_err = Some(ex),
                Err(ex) => return Err(ex),
            }
        }
        for root in &fallback_nets {
            if let Some(hit) = self.try_tee_net(
                root, fluid, target, rate, reserve, anchors, pole, world, avoid, allow_expand, vent.as_deref(), &mut errs,
            )? {
                return Ok(hit);
            }
        }
        if let Some(err) = natural_err {
            return Err(err);
        }
        Err(supply_err(format!("{} 没有能分接的管网（{}）：先建对应流体生产模块", fluid, if errs.is_empty() { "还没有建它的生产方".to_string() } else { errs.join("；") })))
    }

    /// 流体根网余量不够：在它的抽油机附近的井再放抽油机，各拉支线接回这张网。
    fn more_pumpjacks(&self, root: &SupplyRec, need: f64, world: &[Entity], avoid: &TS, pole: &str, fluid: &str, resource: &str) -> Result<(Vec<Entity>, f64)> {
        let data = self.data();
        let fam: Vec<&SupplyRec> = self.sup.recs.values().filter(|r| r.fluid.as_ref().map(|f| f.root == root.id).unwrap_or(false)).collect();
        let pjs: Vec<&Entity> = fam.iter().flat_map(|r| r.entities.iter()).filter(|e| e.name == "pumpjack").collect();
        let cx = pjs.iter().map(|e| e.x as f64).sum::<f64>() / pjs.len() as f64 + 1.0;
        let cy = pjs.iter().map(|e| e.y as f64).sum::<f64>() / pjs.len() as f64 + 1.0;
        let mut av = avoid.clone();
        av.extend(tiles_of(world));
        let (chosen, total) = self.pick_pumpjacks((py_round0(cx), py_round0(cy)), need, &av, fluid, resource)?;
        if fluid == CRUDE && canonical_planet(&self.c.surface()) == "nauvis"
            && chosen.iter().any(|(pj,_,_)| !pjs.iter().any(|e| (e.x-pj.x).abs().max((e.y-pj.y).abs()) <= 64)) {
            return Err(supply_err("原井群余量不足，改为独立选井，避免跨油田接管"));
        }
        let mut planned: Vec<Entity> = Vec::new();
        let mut branches: Vec<Vec<Entity>> = Vec::new();
        for (pj, o, _) in &chosen {
            planned.push(pj.clone());
            let goals = self.tee_goals(root, *o, &planned);
            let br = self.route(fluid, *o, &goals, world, &planned, avoid, None)?;
            planned.extend(br.iter().cloned());
            branches.push(br);
        }
        let all: Vec<Entity> = world.iter().chain(planned.iter()).cloned().collect();
        let mut taken = tiles_of(&all);
        taken.extend(avoid.iter().copied());
        let mut near: Vec<Tile> = fam.iter().flat_map(|r| r.entities.iter()).filter(|e| data.poles.contains_key(&e.name)).map(|e| e.tile()).collect();
        let mut poles: Vec<Entity> = Vec::new();
        for ((pj, _, _), br) in chosen.iter().zip(branches.iter()) {
            let Some(spot) = Self::ring(pj).into_iter().find(|t| !taken.contains(t) && !avoid.contains(t)) else {
                return Err(supply_err(format!("抽油机 {} 旁边放不下电线杆", tile_repr(pj.tile()))));
            };
            let pe = make(&data, pole, spot.0, spot.1, N)?.role("power");
            taken.insert(spot);
            let pts: Vec<Tile> = br.iter().map(Entity::tile).chain(near.iter().copied()).chain([spot]).collect();
            let pole_fill = if let (Some(x0), Some(x1), Some(y0), Some(y1)) = (
                pts.iter().map(|t| t.0).min(),
                pts.iter().map(|t| t.0).max(),
                pts.iter().map(|t| t.1).min(),
                pts.iter().map(|t| t.1).max(),
            ) {
                self.aquilo_fillable_in_box((x0 - 16, y0 - 16, x1 + 17, y1 + 17), true)?
            } else {
                None
            };
            let keepout = if self.aquilo_overlay_flags().0 {
                aquilo_pole_keepout(&all)
            } else {
                TS::default()
            };
            let mut pole_taken = taken.clone();
            pole_taken.extend(keepout.iter().copied());
            let ps = match self.sup.poles_along_on_fill(&densify(br), &[spot], &near, pole, &pole_taken, pole_fill.as_ref()) {
                Ok(ps) => ps,
                Err(e) if is_supply_err(&e) && !keepout.is_empty() => {
                    self.sup.poles_along_on_fill(&densify(br), &[spot], &near, pole, &taken, pole_fill.as_ref())?
                }
                Err(e) => return Err(e),
            };
            taken.extend(ps.iter().map(|e| e.tile()));
            near.push(spot);
            near.extend(ps.iter().map(|e| e.tile()));
            poles.push(pe);
            poles.extend(ps);
        }
        planned.extend(poles);
        Ok((planned, total))
    }

    /// 管线上每台泵旁边一根杆子，再沿管线往产线方向放杆子直到接上已有的杆子。
    pub fn pump_poles(&self, path: &[Entity], anchors: &[Tile], pole: &str, taken: &mut TS, avoid: &TS) -> Result<Vec<Entity>> {
        self.pump_poles_on_fill(path, anchors, pole, taken, avoid, None)
    }

    pub(crate) fn pump_poles_on_fill(
        &self, path: &[Entity], anchors: &[Tile], pole: &str, taken: &mut TS,
        avoid: &TS, fillable: Option<&TS>,
    ) -> Result<Vec<Entity>> {
        let data = self.data();
        let mut out = Vec::new();
        let mut near: Vec<Tile> = anchors.to_vec();
        let auto_fill = if fillable.is_none() && self.aquilo_overlay_flags().0 && path.iter().any(|p| p.name == PUMP) {
            let pts: Vec<Tile> = path.iter().map(Entity::tile).chain(anchors.iter().copied()).collect();
            if let (Some(x0), Some(x1), Some(y0), Some(y1)) = (
                pts.iter().map(|t| t.0).min(),
                pts.iter().map(|t| t.0).max(),
                pts.iter().map(|t| t.1).min(),
                pts.iter().map(|t| t.1).max(),
            ) {
                self.aquilo_fillable_in_box((x0 - 16, y0 - 16, x1 + 17, y1 + 17), true)?
            } else {
                None
            }
        } else {
            None
        };
        let eff_fill = fillable.or(auto_fill.as_ref());
        let tech = self.c.tech();
        let mut pole_tiers: Vec<String> = Vec::new();
        if data.poles.contains_key(pole) {
            pole_tiers.push(pole.to_string());
        }
        for cand in ["medium-electric-pole", "substation"] {
            if !pole_tiers.iter().any(|p| p == cand)
                && data.poles.contains_key(cand)
                && tech.entity_enabled(cand, &data)
            {
                pole_tiers.push(cand.to_string());
            }
        }
        let max_scan_r = pole_tiers
            .iter()
            .filter_map(|name| data.poles.get(name))
            .map(|spec| spec.supply_distance.ceil() as i64)
            .max()
            .unwrap_or(2);
        let default_small_spec = data.poles.get("small-electric-pole");
        for (i, p) in path.iter().enumerate() {
            if p.name != PUMP {
                continue;
            }
            if let Some(small) = default_small_spec {
                if near.iter().any(|&a| pole_covers_entity(a, small, p)) {
                    continue;
                }
            }
            let mut dp = densify(&path[..i + 1]);
            dp.reverse();
            let box_ = self.scan_grid_aquilo(
                p.x - max_scan_r,
                p.y - max_scan_r,
                p.x + p.w + max_scan_r,
                p.y + p.h + max_scan_r,
                true,
            )?;
            let blocked = box_.blocked_tiles(self.c.s_margin(), eff_fill);
            let mut reason = format!("泵 {} 旁边放不下电线杆", tile_repr(p.tile()));
            let mut choice: Option<(String, Tile, Vec<Entity>)> = None;
            'tier_loop: for cand_pole in &pole_tiers {
                let Some(spec) = data.poles.get(cand_pole) else {
                    continue;
                };
                let (pw, ph) = spec.size;
                let r = spec.supply_distance.ceil() as i64;
                let mut candidates: Vec<(i64, Tile)> = Vec::new();
                for py in (p.y - r)..=(p.y + p.h + r - ph) {
                    for px in (p.x - r)..=(p.x + p.w + r - pw) {
                        let spot = (px, py);
                        if !pole_covers_entity(spot, spec, p) {
                            continue;
                        }
                        let clear = (0..pw).all(|dx| {
                            (0..ph).all(|dy| {
                                let t = (px + dx, py + dy);
                                !taken.contains(&t) && !avoid.contains(&t) && !blocked.contains(&t)
                            })
                        });
                        if !clear {
                            continue;
                        }
                        let dx = if px + pw <= p.x {
                            p.x - (px + pw) + 1
                        } else if px >= p.x + p.w {
                            px - (p.x + p.w) + 1
                        } else {
                            0
                        };
                        let dy = if py + ph <= p.y {
                            p.y - (py + ph) + 1
                        } else if py >= p.y + p.h {
                            py - (p.y + p.h) + 1
                        } else {
                            0
                        };
                        candidates.push((dx.max(dy), spot));
                    }
                }
                candidates.sort_by_key(|&(ring_dist, tile)| {
                    let uses_fill = eff_fill.is_some_and(|fill| {
                        (0..pw).any(|dx| (0..ph).any(|dy| fill.contains(&(tile.0 + dx, tile.1 + dy))))
                    });
                    (uses_fill, ring_dist, tile.1, tile.0)
                });
                let relay_pole = if pw == 1 && ph == 1 { cand_pole.as_str() } else { pole };
                for (_, spot) in candidates {
                    let mut pole_taken = taken.clone();
                    pole_taken.extend(avoid.iter().copied());
                    for dx in 0..pw {
                        for dy in 0..ph {
                            pole_taken.insert((spot.0 + dx, spot.1 + dy));
                        }
                    }
                    let result = self.sup.poles_along_on_fill(&dp, &[spot], &near, relay_pole, &pole_taken, eff_fill);
                    match result {
                        Ok(extensions) => {
                            choice = Some((cand_pole.clone(), spot, extensions));
                            break 'tier_loop;
                        }
                        Err(error) if is_supply_err(&error) => reason = error.to_string(),
                        Err(error) => return Err(error),
                    }
                }
            }
            let (chosen_pole, spot, extensions) = choice.ok_or_else(|| supply_err(reason))?;
            let placed = make(&data, &chosen_pole, spot.0, spot.1, N)?.role("power");
            for t in placed.tiles() {
                taken.insert(t);
            }
            out.push(placed);
            taken.extend(extensions.iter().map(|e| e.tile()));
            near.push(spot);
            near.extend(extensions.iter().map(|e| e.tile()));
            out.extend(extensions);
        }
        Ok(out)
    }

    pub fn supply(&mut self, sid: &str, fluid: &str, target: Tile, rate: f64, anchors: &[Tile], mode: &str, pole: &str, reserve: f64, attempts: usize, extra_world: &[Entity], allow_expand: bool) -> Result<Json> {
        if let Some(record) = self.sup.recs.get(sid) {
            return Ok(json!({"ok": true, "id": sid, "job":record.job, "skipped": "已建过"}));
        }
        let mut avoid = TS::default();
        let mut last = String::new();
        for attempt in 0..attempts {
            let mut world = self.world_entities();
            world.extend(extra_world.iter().cloned());
            // A shore east of the bus may be the only near one. Room to grow that the district
            // has given back must not send the pipe around the other end.
            let relaxed = self.sup.relax_east_reserve(fluid == WATER && super::reserve::released(&self.c));
            let planned = self.plan(fluid, target, rate, reserve, anchors, pole, &world, &avoid, allow_expand);
            self.sup.relax_east_reserve(relaxed);
            let (planned, info) = match planned {
                Ok(v) => v,
                Err(ex) if is_supply_err(&ex) => return Ok(json!({"ok": false, "id": sid, "reason": ex.to_string(), "attempt": attempt + 1})),
                Err(ex) => return Err(ex),
            };
            if fluid == CRUDE {
                if let Some(reason) = self.extent_issues(&world,&planned).into_iter().next() {
                    return Ok(json!({"ok":false,"id":sid,"reason":reason}));
                }
            }
            let before: HashSet<(String, Option<Tile>)> = self.check_fluid_net(&world, true).issues.iter().map(|i| (i.kind.clone(), i.at)).collect();
            let all: Vec<Entity> = world.iter().chain(planned.iter()).cloned().collect();
            let after = self.check_fluid_net(&all, true);
            let new: Vec<String> = after.issues.iter().filter(|i| !before.contains(&(i.kind.clone(), i.at))).map(|i| i.detail.clone()).collect();
            if !new.is_empty() {
                let l: Vec<String> = new.iter().take(3).map(|s| py_str_repr(s)).collect();
                return Ok(json!({"ok": false, "id": sid, "reason": format!("管线流体检查不过：[{}]", l.join(", "))}));
            }
            let specs = self.c.to_specs(&planned);
            let mut pre = self.c.bridge().call("check_placement", json!({"entities": specs, "mode": mode, "surface": self.c.surface()}))?;
            let mut conflicts: Vec<Json> = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
            let mut pf = pre.get("preflight").and_then(|p| p.get("conflict")).and_then(as_i64).unwrap_or(0);
            if (!conflicts.is_empty() || pf != 0)
                && self.ensure_aquilo_ground(&planned, mode, &format!("fluid:{sid}"), &conflicts, pf, &pre)?
            {
                pre = self.c.bridge().call("check_placement", json!({"entities": specs, "mode": mode, "surface": self.c.surface()}))?;
                conflicts = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
                pf = pre.get("preflight").and_then(|p| p.get("conflict")).and_then(as_i64).unwrap_or(0);
            }
            if conflicts.is_empty() && pf == 0 {
                let sub = self.c.bridge().call("build", json!({"entities": specs, "mode": mode, "label": format!("fluid:{}", sid), "atomic": true, "surface": self.c.surface()}))?;
                if !sub.get("accepted").map(truthy).unwrap_or(false) {
                    return Ok(json!({"ok": false, "id": sid, "reason": format!("游戏拒绝施工：{}", sub.get("reason").map(py_repr).unwrap_or_else(|| "None".into()))}));
                }
                let cap = host_capability(&self.c, Some(mode), None);
                let job = sub.get("job").and_then(as_i64);
                if !cap.requires_walkable_corridor {
                    if let Some(j) = job {
                        self.c.wait_job(j, 30.0)?;
                    }
                }
                let net = if info.source == "tee" {
                    let rid = info.root.clone().unwrap();
                    let root = self.sup.recs.get_mut(&rid).unwrap();
                    let f = root.fluid.as_mut().unwrap();
                    f.load += rate;
                    f.cap += info.added_cap.unwrap_or(0.0);
                    FluidNet { fluid: fluid.into(), cap: 0.0, load: rate, root: rid, tee: vec![] }
                } else {
                    FluidNet { fluid: fluid.into(), cap: info.cap.unwrap_or(0.0), load: rate, root: sid.into(), tee: vec![] }
                };
                self.sup.recs.insert(sid.into(), SupplyRec { id: sid.into(), items: vec![fluid.into()], target, d: 0, entities: planned.clone(), job, mines: vec![], feeds: IndexMap::new(), fluid: Some(net) });
                let cor_ents: Vec<Entity> = planned.iter().filter(|e| e.name == PIPE || e.name == PTG || e.name == PUMP).cloned().collect();
                let mut recs = Map::new();
                for (k, v) in &self.sup.recs {
                    recs.insert(k.clone(), serde_json::to_value(v).unwrap_or(Value::Null));
                }
                let mut ddu = IndexMap::new();
                ddu.insert(self.sup.store_key(), Value::Object(recs));
                if fluid == CRUDE {
                    if let Some(record) = self.oil_policy().record(&planned) {
                        ddu.insert(format!("_oil_supply:{sid}"), record);
                    }
                }
                self.c.commit_logistics_artifacts(CommitArgs {
                    description: format!("fluid_supply:{}", sid),
                    corridor_id: Some(format!("cor:pipe:{}", sid)),
                    corridor_kind: Some("pipe_trunk".into()),
                    corridor_entities: cor_ents,
                    port_kind: Some("fluid".into()),
                    port_resources: vec![fluid.into()],
                    port_target: Some(target),
                    connector_id: format!("cor:pipe:{}", sid),
                    built_entities: planned.clone(),
                    module_id: sid.into(),
                    district_data_updates: ddu,
                    ..Default::default()
                })?;
                let path = &info.path;
                let cnt = |n: &str, v: &[Entity]| v.iter().filter(|e| e.name == n).count();
                let mut res = json!({
                    "ok": true, "id": sid, "job": sub.get("job").cloned().unwrap_or(Value::Null), "source": info.source,
                    "entities": planned.len(), "pipes": cnt(PIPE, path), "ptg": cnt(PTG, path), "pumps": cnt(PUMP, &planned),
                    "power_kw": PUMPJACK_KW * cnt("pumpjack", &planned) as f64 + PUMP_KW * cnt(PUMP, &planned) as f64,
                    "missing": sub.get("missing").filter(|v| truthy(v)).cloned().unwrap_or(Value::Null),
                });
                if let Some(r) = &info.root {
                    res["root"] = json!(r);
                }
                if let Some(c) = info.cap {
                    res["cap"] = json!(py_round(c, 2));
                }
                if let Some(p) = info.pumpjacks {
                    res["pumpjacks"] = json!(p);
                }
                res["poles"] = json!(info.poles);
                if let Some(a) = info.added_cap {
                    res["added_cap"] = json!(py_round(a, 2));
                }
                return Ok(res);
            }
            for cf in &conflicts {
                if let (Some(fx), Some(fy)) = (cf.get("x").and_then(as_f64), cf.get("y").and_then(as_f64)) {
                    let (cx, cy) = (fx.floor() as i64, fy.floor() as i64);
                    for dx in -1..=1 {
                        for dy in -1..=1 {
                            avoid.insert((cx + dx, cy + dy));
                        }
                    }
                }
            }
            let parts: Vec<String> = conflicts
                .iter()
                .take(3)
                .map(|c| {
                    let what = c.get("what").filter(|v| truthy(v)).or(c.get("name")).cloned().unwrap_or(Value::Null);
                    py_tuple_repr(&[what, c.get("x").cloned().unwrap_or(Value::Null), c.get("y").cloned().unwrap_or(Value::Null), c.get("reason").cloned().unwrap_or(Value::Null)])
                })
                .collect();
            last = format!("冲突 {} 处，例 [{}]", conflicts.len(), parts.join(", "));
        }
        Ok(json!({"ok": false, "id": sid, "reason": format!("连续 {} 次预检都有冲突：{}", attempts, last)}))
    }

    /// 将额外产口（如低温科技包回流的 fluoroketone-hot）并入已建成的同种流体根管网，并累加其可用产能与负载。
    pub fn attach_producer(
        &mut self,
        sid: &str,
        root_id: &str,
        fluid: &str,
        producer_at: Tile,
        added_cap: f64,
        extra_load: f64,
        anchors: &[Tile],
        mode: &str,
        pole: &str,
        attempts: usize,
        extra_world: &[Entity],
    ) -> Result<Json> {
        if let Some(record) = self.sup.recs.get(sid) {
            return Ok(json!({"ok": true, "id": sid, "job": record.job, "skipped": "已建过"}));
        }
        let Some(root) = self.sup.recs.get(root_id).cloned() else {
            return Ok(json!({"ok": false, "id": sid, "reason": format!("找不到可并入的流体根网 {root_id}")}));
        };
        let mut avoid = TS::default();
        let mut last = String::new();
        for attempt in 0..attempts {
            let mut world = self.world_entities();
            world.extend(extra_world.iter().cloned());
            let goals = self.tee_goals(&root, producer_at, &[]);
            if goals.is_empty() {
                return Ok(json!({"ok": false, "id": sid, "reason": format!("{root_id} 没有可并入的管段")}));
            }
            let path = match self.route_leg(fluid, producer_at, &goals, &world, &[], &avoid, None) {
                Ok(p) => p,
                Err(ex) if is_supply_err(&ex) => {
                    return Ok(json!({"ok": false, "id": sid, "reason": ex.to_string(), "attempt": attempt + 1}));
                }
                Err(ex) => return Err(ex),
            };
            let mut taken = tiles_of(&world);
            taken.extend(tiles_of(&path));
            let pp = match self.pump_poles(&path, anchors, pole, &mut taken, &avoid) {
                Ok(poles) => poles,
                Err(ex) if is_supply_err(&ex) => {
                    return Ok(json!({"ok": false, "id": sid, "reason": ex.to_string(), "attempt": attempt + 1}));
                }
                Err(ex) => return Err(ex),
            };
            let mut planned = path.clone();
            planned.extend(pp);
            let before: HashSet<(String, Option<Tile>)> = self.check_fluid_net(&world, true).issues.iter().map(|i| (i.kind.clone(), i.at)).collect();
            let all: Vec<Entity> = world.iter().chain(planned.iter()).cloned().collect();
            let after = self.check_fluid_net(&all, true);
            let new: Vec<String> = after.issues.iter().filter(|i| !before.contains(&(i.kind.clone(), i.at))).map(|i| i.detail.clone()).collect();
            if !new.is_empty() {
                let l: Vec<String> = new.iter().take(3).map(|s| py_str_repr(s)).collect();
                return Ok(json!({"ok": false, "id": sid, "reason": format!("回流支线流体检查不过：[{}]", l.join(", "))}));
            }
            let specs = self.c.to_specs(&planned);
            let mut pre = self.c.bridge().call("check_placement", json!({"entities": specs, "mode": mode, "surface": self.c.surface()}))?;
            let mut conflicts: Vec<Json> = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
            let mut pf = pre.get("preflight").and_then(|p| p.get("conflict")).and_then(as_i64).unwrap_or(0);
            if (!conflicts.is_empty() || pf != 0)
                && self.ensure_aquilo_ground(&planned, mode, &format!("fluid:{sid}"), &conflicts, pf, &pre)?
            {
                pre = self.c.bridge().call("check_placement", json!({"entities": specs, "mode": mode, "surface": self.c.surface()}))?;
                conflicts = lua_list(pre.get("conflicts").unwrap_or(&Value::Null)).to_vec();
                pf = pre.get("preflight").and_then(|p| p.get("conflict")).and_then(as_i64).unwrap_or(0);
            }
            if conflicts.is_empty() && pf == 0 {
                let sub = self.c.bridge().call("build", json!({"entities": specs, "mode": mode, "label": format!("fluid:{}", sid), "atomic": true, "surface": self.c.surface()}))?;
                if !sub.get("accepted").map(truthy).unwrap_or(false) {
                    return Ok(json!({"ok": false, "id": sid, "reason": format!("游戏拒绝施工：{}", sub.get("reason").map(py_repr).unwrap_or_else(|| "None".into()))}));
                }
                let cap = host_capability(&self.c, Some(mode), None);
                let job = sub.get("job").and_then(as_i64);
                if !cap.requires_walkable_corridor {
                    if let Some(j) = job {
                        self.c.wait_job(j, 30.0)?;
                    }
                }
                if let Some(root_mut) = self.sup.recs.get_mut(root_id).and_then(|r| r.fluid.as_mut()) {
                    root_mut.cap += added_cap;
                    root_mut.load += extra_load;
                    if !root_mut.tee.contains(&producer_at) {
                        root_mut.tee.push(producer_at);
                    }
                }
                let net = FluidNet { fluid: fluid.into(), cap: 0.0, load: extra_load, root: root_id.into(), tee: vec![producer_at] };
                self.sup.recs.insert(sid.into(), SupplyRec { id: sid.into(), items: vec![fluid.into()], target: producer_at, d: 0, entities: planned.clone(), job, mines: vec![], feeds: IndexMap::new(), fluid: Some(net) });
                let cor_ents: Vec<Entity> = planned.iter().filter(|e| e.name == PIPE || e.name == PTG || e.name == PUMP).cloned().collect();
                let mut recs = Map::new();
                for (k, v) in &self.sup.recs {
                    recs.insert(k.clone(), serde_json::to_value(v).unwrap_or(Value::Null));
                }
                let mut ddu = IndexMap::new();
                ddu.insert(self.sup.store_key(), Value::Object(recs));
                self.c.commit_logistics_artifacts(CommitArgs {
                    description: format!("fluid_return:{}", sid),
                    corridor_id: Some(format!("cor:pipe:{}", sid)),
                    corridor_kind: Some("pipe_trunk".into()),
                    corridor_entities: cor_ents,
                    port_kind: Some("fluid".into()),
                    port_resources: vec![fluid.into()],
                    port_target: Some(producer_at),
                    connector_id: format!("cor:pipe:{}", sid),
                    built_entities: planned.clone(),
                    module_id: sid.into(),
                    district_data_updates: ddu,
                    ..Default::default()
                })?;
                return Ok(json!({
                    "ok": true, "id": sid, "job": sub.get("job").cloned().unwrap_or(Value::Null),
                    "source": "return_tee", "root": root_id, "added_cap": py_round(added_cap, 3),
                    "entities": planned.len(),
                }));
            }
            for cf in &conflicts {
                if let (Some(fx), Some(fy)) = (cf.get("x").and_then(as_f64), cf.get("y").and_then(as_f64)) {
                    let (cx, cy) = (fx.floor() as i64, fy.floor() as i64);
                    for dx in -1..=1 {
                        for dy in -1..=1 {
                            avoid.insert((cx + dx, cy + dy));
                        }
                    }
                }
            }
            let parts: Vec<String> = conflicts
                .iter()
                .take(3)
                .map(|c| {
                    let what = c.get("what").filter(|v| truthy(v)).or(c.get("name")).cloned().unwrap_or(Value::Null);
                    py_tuple_repr(&[what, c.get("x").cloned().unwrap_or(Value::Null), c.get("y").cloned().unwrap_or(Value::Null), c.get("reason").cloned().unwrap_or(Value::Null)])
                })
                .collect();
            last = format!("冲突 {} 处，例 [{}]", conflicts.len(), parts.join(", "));
        }
        Ok(json!({"ok": false, "id": sid, "reason": format!("回流支线连续 {} 次预检都有冲突：{}", attempts, last)}))
    }

    /// 读取未接通流体 ExternalPort 并铺设管线连通。
    pub fn connect_unconnected_ports(&mut self, district_id: Option<&str>, fluid: Option<&str>, mode: Option<&str>, pole: Option<&str>) -> Result<Json> {
        let did = district_id.map(String::from).unwrap_or_else(|| self.c.active_district_id());
        if did != self.c.active_district_id() {
            let sc = self.c.with_district(&did);
            let mut ssup = Supplier::new(sc.clone())?;
            let mut sfl = FluidSupplier::new(sc, &mut ssup);
            return sfl.connect_unconnected_ports(Some(&did), fluid, mode, pole);
        }
        let data = self.data();
        let cap = host_capability(&self.c, mode, None);
        let eff_mode = cap.build_mode.clone();
        let ports = self.c.get_unconnected_ports(Some(&did), Some("fluid"), Some("in"), fluid);
        let use_pole = pole.map(String::from).unwrap_or_else(|| self.c.tech().best("pole", &data, None));
        let anchors = self.c.bus_poles(Some(&did));
        let mut connected = Vec::new();
        for port in ports {
            let sid = format!("port:{}", port.port_id);
            let rate = if port.rate != 0.0 { port.rate } else { 10.0 };
            let res = self.supply(&sid, &port.resource, port.tile, rate, &anchors, &eff_mode, &use_pole, 0.0, 3, &[], true)?;
            let mut o = Map::new();
            o.insert("port_id".into(), json!(port.port_id));
            if let Some(m) = res.as_object() {
                for (k, v) in m {
                    o.insert(k.clone(), v.clone());
                }
            }
            connected.push(Value::Object(o));
        }
        let ok = connected.iter().all(|r| r.get("ok").map(truthy).unwrap_or(false));
        Ok(json!({"ok": ok, "district_id": did, "connected": connected}))
    }
}

pub type FluidLogistics<'a> = FluidSupplier<'a>;

/// On Aquilo, reserve aligned thermal crossing gate columns/rows (`x % 24 == 0` / `y % 24 == 0`)
/// and 1-tile corridors sandwiched between parallel pipes so electric poles placed along pipelines
/// never seal off a surface pipe from heat-pipe reachability.
fn aquilo_pole_keepout(entities: &[Entity]) -> TS {
    let mut pipes: HashSet<Tile> = HashSet::new();
    for e in entities {
        if matches!(e.name.as_str(), PIPE | PTG) {
            pipes.insert(e.tile());
        }
    }
    let mut keepout = TS::default();
    for &(px, py) in &pipes {
        for dx in -1..=1 {
            for dy in -1..=1 {
                let t = (px + dx, py + dy);
                if pipes.contains(&t) {
                    continue;
                }
                let on_gate = t.0.rem_euclid(24) == 0 || t.1.rem_euclid(24) == 0;
                let pinched_ns = pipes.contains(&(t.0, t.1 - 1)) && pipes.contains(&(t.0, t.1 + 1));
                let pinched_ew = pipes.contains(&(t.0 - 1, t.1)) && pipes.contains(&(t.0 + 1, t.1));
                if on_gate || pinched_ns || pinched_ew {
                    keepout.insert(t);
                }
            }
        }
    }
    keepout
}

#[allow(dead_code)]
fn _unused(_: (f64, &str, &dyn Fn(Error) -> String)) {
    let _ = as_str_lossy;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TeeBand {
    Primary,
    Fallback,
    Skip,
}

pub(crate) fn tee_distance_band(min_dist: f64, has_natural_source: bool) -> TeeBand {
    if !has_natural_source || min_dist <= MAX_NATURAL_TEE_DIST {
        TeeBand::Primary
    } else if min_dist <= MAX_FALLBACK_TEE_DIST {
        TeeBand::Fallback
    } else {
        TeeBand::Skip
    }
}

pub(crate) fn select_tee_goals(pipes: &[Tile], root_tees: &[Tile], target: Tile) -> (HashSet<Tile>, Option<f64>) {
    let mut sorted_pipes: Vec<(f64, Tile)> = pipes.iter().map(|&t| (dist_i(t, target), t)).collect();
    sorted_pipes.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let min_pipe = sorted_pipes.first().map(|(d, _)| *d);
    let min_tee = root_tees
        .iter()
        .map(|&t| dist_i(t, target))
        .min_by(|a, b| a.total_cmp(b));
    let Some(nearest) = (match (min_pipe, min_tee) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }) else {
        return (HashSet::new(), None);
    };
    let cutoff = nearest + TEE_GOAL_WINDOW;
    let first: HashSet<Tile> = sorted_pipes
        .iter()
        .enumerate()
        .take(TEE_GOALS)
        .filter(|(idx, (d, _))| *idx < MIN_TEE_PIPES || *d <= cutoff)
        .map(|(_, (_, t))| *t)
        .collect();
    let mut out = neighbours(&first);
    for &t in root_tees {
        if sorted_pipes.is_empty() || dist_i(t, target) <= cutoff {
            out.insert(t);
        }
    }
    let all: HashSet<Tile> = pipes.iter().copied().collect();
    out.retain(|t| !all.contains(t));
    (out, Some(nearest))
}

fn pole_covers_entity(spot: Tile, pole: &crate::rules::gamedata::Pole, entity: &Entity) -> bool {
    let (pw, ph) = pole.size;
    let cx = spot.0 as f64 + pw as f64 / 2.0;
    let cy = spot.1 as f64 + ph as f64 / 2.0;
    let sd = pole.supply_distance;
    cx - sd < (entity.x + entity.w) as f64 - 0.25
        && cx + sd > entity.x as f64 + 0.25
        && cy - sd < (entity.y + entity.h) as f64 - 0.25
        && cy + sd > entity.y as f64 + 0.25
}

pub(crate) fn well_capacity(amount: f64) -> f64 {
    2f64.max(WELL_RATE * amount / WELL_FULL)
}

pub(crate) fn group_wells_by_proximity(wells: &[(i64, i64, f64)], max_span: i64) -> Vec<Vec<(i64, i64, f64)>> {
    let mut groups: Vec<Vec<(i64, i64, f64)>> = Vec::new();
    for &w in wells {
        if let Some(group) = groups
            .iter_mut()
            .find(|g| (w.0 - g[0].0).abs().max((w.1 - g[0].1).abs()) <= max_span)
        {
            group.push(w);
        } else {
            groups.push(vec![w]);
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logistics::base::pump_tile_ok;

    #[test]
    fn aquilo_grid_rewrite_unblocks_meltable_shore_while_preserving_ammoniacal_ocean_intake() {
        let mut grid = Grid::new(0, 0, 5, 4);
        grid.put_chunk(0, 0, &[
            json!("IIIII"),
            json!("MMMMM"),
            json!("MMMMM"),
            json!("MMXMM"),
        ]);
        // Before rewrite: meltable shore is rejected by pump_tile_ok.
        assert!(!pump_tile_ok(&grid, (2, 1), N));

        // Rewrite meltable ('M') only: offshore pump fits on (2,1) facing North into 'I',
        // outlet (2,2) is free, while cliff 'X' stays blocked.
        let mut shore = grid.clone();
        FluidSupplier::rewrite_aquilo_grid(&mut shore, true, false, false);
        assert!(pump_tile_ok(&shore, (2, 1), N));
        assert!(is_free_ch(shore.at((2, 2))));
        assert_eq!(shore.at((2, 0)), b'I');
        assert_eq!(shore.at((2, 3)), b'X');

        // Rewrite both 'M' and 'I' (cross-channel pipe fallback): ocean becomes routable,
        // hard obstacle 'X' remains blocked.
        let mut cross = grid;
        FluidSupplier::rewrite_aquilo_grid(&mut cross, true, true, false);
        assert!(is_free_ch(cross.at((2, 0))));
        assert!(is_free_ch(cross.at((2, 1))));
        assert!(!is_free_ch(cross.at((2, 3))));

        // Nauvis/Gleba landfill fallback rewrites '~' and 'W' to '.', leaving 'X' blocked.
        let mut lake = Grid::new(0, 0, 4, 1);
        lake.put_chunk(0, 0, &[json!("~WX.")]);
        FluidSupplier::rewrite_aquilo_grid(&mut lake, false, false, true);
        assert!(is_free_ch(lake.at((0, 0))));
        assert!(is_free_ch(lake.at((1, 0))));
        assert!(!is_free_ch(lake.at((2, 0))));
    }

    #[test]
    fn vent_resource_maps_all_aquilo_vents() {
        assert_eq!(vent_resource_of("crude-oil"), Some("crude-oil"));
        assert_eq!(vent_resource_of("lithium-brine"), Some("lithium-brine"));
        assert_eq!(vent_resource_of("fluorine"), Some("fluorine-vent"));
        assert_eq!(vent_resource_of("ammonia"), None);
    }

    #[test]
    fn port_exit_rays_open_recessed_aquilo_fluid_ports_for_start_and_goal() {
        use crate::geometry::bus_layout::ModuleRec;
        use crate::geometry::templates::base::Port;

        let m_out = ModuleRec {
            id: "p1:s1-ice".into(),
            name: "cryo:ammoniacal-solution-separation".into(),
            kind: "sa_cryo".into(),
            x: -10,
            y: 8,
            width: 13,
            height: 19, // heat-pipes extend south to y=26, padded box y1=28
            entities: vec![],
            ports: vec![Port::new("out", "ammonia", vec!["ammonia".into()], -1, 23, S, 22.5).external()],
            external: vec!["ammonia".into()],
            warnings: vec![],
            info: Default::default(),
        };
        let m_in = ModuleRec {
            id: "p1:s4-lithium".into(),
            name: "cryo:lithium".into(),
            kind: "sa_cryo".into(),
            x: 32,
            y: 8,
            width: 14,
            height: 21, // heat-pipes extend south to y=28, padded box y1=30
            entities: vec![],
            ports: vec![Port::new("in", "ammonia", vec!["ammonia".into()], 42, 25, N, 0.53).external()],
            external: vec!["ammonia".into()],
            warnings: vec![],
            info: Default::default(),
        };
        let ends: HashSet<Tile> = [(-1, 24), (42, 26)].into_iter().collect();
        let rays = FluidSupplier::port_exit_rays(&[m_out, m_in], &ends, "ammonia");
        for y in 24..=28 {
            assert!(rays.contains(&(-1, y)), "missing outlet ray tile (-1, {y})");
        }
        assert!(!rays.contains(&(-1, 29)));
        for y in 26..=30 {
            assert!(rays.contains(&(42, y)), "missing inlet ray tile (42, {y})");
        }
        assert!(!rays.contains(&(42, 31)));
        assert!(!rays.contains(&(0, 24)), "neighboring heat-pipe column must not be opened");
    }

    #[test]
    fn aquilo_pole_keepout_preserves_thermal_gates_and_inter_pipe_corridors() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut ents = Vec::new();
        // Two parallel pipes at y=28 and y=30, with an aligned x=48 gate in y=28.
        for x in 46..=56 {
            if x != 48 {
                ents.push(make(&data, if x == 47 || x == 49 { PTG } else { PIPE }, x, 28, N).unwrap());
            }
            ents.push(make(&data, PIPE, x, 30, N).unwrap());
        }
        let keepout = aquilo_pole_keepout(&ents);
        assert!(keepout.contains(&(48, 28)), "x=48 thermal gate tile must stay pole-free");
        assert!(keepout.contains(&(48, 27)), "north approach to x=48 gate must stay pole-free");
        assert!(keepout.contains(&(48, 29)), "south approach to x=48 gate must stay pole-free");
        assert!(keepout.contains(&(53, 29)), "1-tile corridor between parallel pipes must stay pole-free");
        assert!(!keepout.contains(&(53, 31)), "open outer side away from gates stays available for poles");
    }

    #[test]
    fn pole_hops_obeys_avoid_tiles_when_merged_into_taken() {
        // When check_placement flags a pole on a cliff (-1020, 654), FluidSupplier::supply adds
        // its 3x3 neighborhood to `avoid`; merging `avoid` into `taken` forces pole_hops to step
        // clear on retry instead of repeating the same cliff conflict 3 times.
        let mut bad = TS::default();
        for dx in -1..=1 {
            for dy in -1..=1 {
                bad.insert((-1020 + dx, 654 + dy));
            }
        }
        let hops = Supplier::pole_hops((-1020, 660), &[(-1020, 648)], &bad, 7.5, (-1030, 640, -1010, 670), 4000)
            .expect("should route pole chain around avoided cliff tiles");
        assert!(!hops.is_empty());
        assert!(hops.iter().all(|t| !bad.contains(t)), "hops hit avoided cliff tile: {hops:?}");
    }

    #[test]
    fn pole_covers_entity_matches_small_and_medium_pole_supply_radii() {
        let data = crate::rules::gamedata::bundled_space_age();
        let small = &data.poles["small-electric-pole"];
        let medium = &data.poles["medium-electric-pole"];
        let pump = make(&data, PUMP, 2693, -248, N).unwrap();
        // Ring-2 tile powers a pump via small-electric-pole (supply_distance=2.5).
        assert!(pole_covers_entity((2691, -248), small, &pump));
        assert!(!pole_covers_entity((2690, -248), small, &pump));
        // Ring-3 tile powers a pump via medium-electric-pole (supply_distance=3.5).
        assert!(pole_covers_entity((2690, -248), medium, &pump));
        assert!(!pole_covers_entity((2689, -248), medium, &pump));
    }

    #[test]
    fn select_tee_goals_windows_multi_branch_pipe_net_near_target() {
        // Multi-branch crude-oil network spanning x=654..2195 (1,541 tiles) with root tee at (654,-231).
        let mut pipes = Vec::new();
        for x in (654..=2194).step_by(20) {
            pipes.push((x, -231));
        }
        pipes.push((2195, -231));
        pipes.push((654, -686));
        let root_tees = vec![(654, -231)];
        let target = (2240, -231);
        let (goals, nearest) = select_tee_goals(&pipes, &root_tees, target);
        let nearest = nearest.expect("should report closest pipe distance");
        assert!((nearest - 45.0).abs() < 1e-6, "expected nearest=45, got {nearest}");
        let min_x = goals.iter().map(|t| t.0).min().unwrap();
        assert!(
            min_x >= 2000,
            "tee goals must stay tightly windowed near the target instead of spanning back to x=654 (min_x={min_x})"
        );
        assert!(!goals.contains(&(654, -231)), "distant root tee must not blow up bounding box");
        assert!(!goals.contains(&(654, -685)), "distant southern oilfield pipes must be excluded");
        assert!(goals.contains(&(2196, -231)), "nearest pipe neighbor must be included");
    }

    #[test]
    fn natural_source_tee_band_prefers_local_wells_over_cross_map_tees() {
        assert_eq!(tee_distance_band(368.0, true), TeeBand::Primary);
        assert_eq!(tee_distance_band(480.0, true), TeeBand::Primary);
        assert_eq!(tee_distance_band(600.0, true), TeeBand::Fallback);
        assert_eq!(tee_distance_band(1141.0, true), TeeBand::Skip);
        // Manufactured fluids without a natural source keep Primary regardless of distance.
        assert_eq!(tee_distance_band(1141.0, false), TeeBand::Primary);
    }

    struct FluidSupplyBridge {
        wells: Vec<(i64, i64, f64)>,
    }

    impl crate::core::Bridge for FluidSupplyBridge {
        fn call(&self, cmd: &str, args: Json) -> crate::core::Result<Json> {
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 1})),
                "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": false})),
                "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                "enemy_bases" => Ok(json!({"points": []})),
                "generate_chunks" => Ok(json!({"missing": 0})),
                "scan_area" => {
                    let a = args["area"].as_array().unwrap();
                    let x0 = a[0][0].as_i64().unwrap();
                    let y0 = a[0][1].as_i64().unwrap();
                    let x1 = a[1][0].as_i64().unwrap();
                    let y1 = a[1][1].as_i64().unwrap();
                    let w = (x1 - x0).max(1) as usize;
                    let h = (y1 - y0).max(1) as usize;
                    Ok(json!({
                        "x0": x0, "y0": y0, "w": w, "h": h,
                        "rows": vec![json!(".".repeat(w)); h],
                        "belts": []
                    }))
                }
                "scan_resources" => {
                    let wants_crude = args["names"]
                        .as_array()
                        .is_some_and(|names| names.iter().any(|n| n == CRUDE));
                    let clusters: Vec<Json> = if wants_crude {
                        self.wells
                            .iter()
                            .map(|&(x, y, _)| {
                                json!({
                                    "resource": CRUDE,
                                    "box": [x - 3, y - 3, x + 4, y + 4],
                                    "center": {"x": x as f64 + 0.5, "y": y as f64 + 0.5}
                                })
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    Ok(json!({"clusters": clusters}))
                }
                "resource_entities" => {
                    let a = args["area"].as_array().unwrap();
                    let x0 = a[0][0].as_f64().unwrap();
                    let y0 = a[0][1].as_f64().unwrap();
                    let x1 = a[1][0].as_f64().unwrap();
                    let y1 = a[1][1].as_f64().unwrap();
                    let rows: Vec<Json> = self
                        .wells
                        .iter()
                        .filter(|&&(x, y, _)| {
                            let (x, y) = (x as f64 + 0.5, y as f64 + 0.5);
                            x >= x0 && x <= x1 && y >= y0 && y <= y1
                        })
                        .map(|&(x, y, amount)| {
                            json!({"name": CRUDE, "x": x as f64 + 0.5, "y": y as f64 + 0.5, "amount": amount})
                        })
                        .collect();
                    Ok(json!({"entities": rows}))
                }
                "check_placement" => Ok(json!({
                    "preflight": {"conflict": 0, "exists": 0, "ok": 1},
                    "conflicts": []
                })),
                "build" => Ok(json!({"accepted": true, "job": 1})),
                "job_status" => Ok(json!({"id": 1, "state": "done"})),
                other => Err(crate::core::Error::Command(format!(
                    "unexpected fluid supply mock call: {other}"
                ))),
            }
        }
    }

    fn crude_supply_entities(wells: Vec<(i64, i64, f64)>, target: Tile) -> Vec<Entity> {
        use crate::core::Settings;
        use crate::logistics::base::LogisticsContext;
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use std::sync::{Arc, RwLock};

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fai-fluid-branch-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::world::WorldStore::new(&dir, "nauvis");
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            state_file: dir.join("world_state.json"),
            ..Settings::default()
        }));
        let bridge: Arc<dyn crate::core::Bridge> =
            Arc::new(FluidSupplyBridge { wells });
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(
            settings,
            perception,
            Some(store),
            Some("bus-test".into()),
            None,
        );
        let mut sup = Supplier::new(ctx.clone()).unwrap();
        let mut fl = FluidSupplier::new(ctx, &mut sup);
        let result = fl
            .supply(
                "oil-test",
                CRUDE,
                target,
                3.0,
                &[],
                "instant",
                "small-electric-pole",
                0.0,
                1,
                &[],
                false,
            )
            .unwrap();
        assert_eq!(result["ok"], true, "{result}");
        let entities = fl.sup.recs.get("oil-test").unwrap().entities.clone();
        let _ = std::fs::remove_dir_all(&dir);
        entities
    }

    #[test]
    fn far_well_side_branches_get_properly_directed_covered_pumps() {
        let target = (50, 50);
        let cases = [
            ("horizontal", vec![(70, 50, 60_000.0), (470, 50, 60_000.0)]),
            ("vertical", vec![(50, 70, 60_000.0), (50, 470, 60_000.0)]),
            ("bent", vec![(70, 50, 60_000.0), (270, 270, 60_000.0)]),
        ];
        let data = crate::rules::gamedata::bundled_space_age();
        for (label, wells) in cases {
            let entities = crude_supply_entities(wells, target);
            let pumps: Vec<&Entity> = entities.iter().filter(|e| e.name == PUMP).collect();
            assert!(!pumps.is_empty(), "{label}: far branch must contain a pump");
            let poles: Vec<&Entity> = entities
                .iter()
                .filter(|e| data.poles.contains_key(&e.name))
                .collect();
            for pump in &pumps {
                let next = add(pump.tile(), pump.d, 1);
                assert!(
                    dist_i(next, target) < dist_i(pump.tile(), target),
                    "{label}: branch pump at {:?} dir {} must push from the well toward the trunk (next {:?})",
                    pump.tile(),
                    pump.d,
                    next
                );
                let covered = poles.iter().any(|pole| {
                    data.poles
                        .get(&pole.name)
                        .is_some_and(|spec| pole_covers_entity(pole.tile(), spec, pump))
                });
                assert!(
                    covered,
                    "{label}: branch pump at {:?} is not covered by any placed pole",
                    pump.tile()
                );
            }
        }
    }

    /// A small walled map: one lake south of the bus behind cliffs, one inside the district,
    /// one open lake behind the bus.
    struct LakesBridge;

    impl LakesBridge {
        fn tile(x: i64, y: i64) -> char {
            let inside = |b: (i64, i64, i64, i64)| b.0 <= x && x < b.2 && b.1 <= y && y < b.3;
            if inside((24, 90, 30, 96)) || inside((28, 18, 34, 24)) || inside((20, -44, 36, -30)) {
                '~'
            } else if !inside((-20, -60, 80, 115)) || (inside((9, 75, 45, 111)) && !inside((21, 87, 33, 99))) {
                'X'
            } else {
                '.'
            }
        }
    }

    impl crate::core::Bridge for LakesBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            match cmd {
                "scan_water" => {
                    let (cx, cy) = (args["center"]["x"].as_f64().unwrap(), args["center"]["y"].as_f64().unwrap());
                    let radius = args["radius"].as_f64().unwrap();
                    let shores: Vec<Json> = [(27.5, 90.5), (30.5, 23.5), (27.5, -30.5)]
                        .into_iter()
                        .filter(|&(x, y): &(f64, f64)| (x - cx).hypot(y - cy) <= radius)
                        .map(|(x, y)| json!({"pos": {"x": x, "y": y}}))
                        .collect();
                    Ok(json!({"shores": shores}))
                }
                "scan_area" => {
                    let a = args["area"].as_array().unwrap();
                    let at = |i: usize, k: usize| a[i][k].as_i64().unwrap();
                    let (x0, y0, x1, y1) = (at(0, 0), at(0, 1), at(1, 0), at(1, 1));
                    let rows: Vec<Json> = (y0..y1).map(|y| json!((x0..x1).map(|x| Self::tile(x, y)).collect::<String>())).collect();
                    Ok(json!({"x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows, "belts": []}))
                }
                other => FluidSupplyBridge { wells: vec![] }.call(other, args),
            }
        }
    }

    #[test]
    fn water_comes_from_behind_the_bus_when_the_near_shore_is_closed_in() {
        use crate::core::{BoxI, Settings};
        use crate::perception::scanner::PerceptionEngine;
        use crate::rules::TechState;
        use std::sync::{Arc, RwLock};

        let dir = std::env::temp_dir().join(format!("fai-fluid-across-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::world::WorldStore::new(&dir, "nauvis");
        let mut tx = crate::world::WorldTransaction::new("lease");
        tx.lease_districts.push(crate::world::DistrictLease {
            district_id: "bus-test".into(),
            kind: "bus".into(),
            bounds: BoxI::new(0, 0, 60, 40),
            ports: vec![],
            allow_internal_traversal: false,
            metadata: Default::default(),
        });
        store.commit(&tx, None).unwrap();
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            state_file: dir.join("world_state.json"),
            ..Settings::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            Arc::new(LakesBridge),
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store), Some("bus-test".into()), None);
        let mut sup = Supplier::new(ctx.clone()).unwrap();
        let mut fl = FluidSupplier::new(ctx, &mut sup);
        let target = (30, 60);
        assert!(fl.pump_sites(target, WATER).unwrap().iter().all(|(pump, _)| pump.y >= 87));
        let result = fl
            .supply("water-test", WATER, target, 10.0, &[], "instant", "small-electric-pole", 0.0, 1, &[], false)
            .unwrap();
        assert_eq!(result["ok"], true, "{result}");
        let pumps: Vec<_> = fl.sup.recs["water-test"].entities.iter().filter(|e| e.name == "offshore-pump").cloned().collect();
        assert_eq!(pumps.len(), 1);
        assert!(pumps[0].y < 0, "pump at {:?}", pumps[0].tile());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn short_well_side_branch_gets_no_pump() {
        let entities = crude_supply_entities(
            vec![(70, 50, 60_000.0), (90, 50, 60_000.0)],
            (50, 50),
        );
        assert!(
            !entities.iter().any(|e| e.name == PUMP),
            "a short side branch must not add a pump"
        );
    }

    #[test]
    fn group_wells_by_proximity_keeps_distant_oil_fields_in_separate_scan_boxes() {
        let wells = vec![
            (3503, -605, 300_000.0),
            (3515, -612, 280_000.0),
            (4250, -180, 320_000.0),
            (3509, -598, 250_000.0),
            (4262, -172, 310_000.0),
        ];
        let groups = group_wells_by_proximity(&wells, 64);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].len(), 3);
        assert_eq!(groups[1].len(), 2);
        assert_eq!(groups[0][0].0, 3503);
        assert_eq!(groups[1][0].0, 4250);
    }
}
