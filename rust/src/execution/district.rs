use crate::core::{BoxI, Error, Json, Map, Result, Tile};
use crate::geometry::{bus_layout::{BusManager, BusState}, templates::base::Layout};
use crate::logistics::LogisticsContext;
use crate::perception::scanner::{is_free_ch, is_site_free_ch, Grid};
use crate::rules::surface_ctx::{canonical_planet, sanitize_bus_id};
use crate::world::{migration::extract_legacy_ports, CorridorLease, DistrictLease, WorldStore, WorldTransaction};
use indexmap::IndexMap;
use serde_json::json;
use std::collections::HashSet;

use super::terrain::WetSlotSpan;

pub(crate) fn store(ctx: &LogisticsContext) -> Result<&WorldStore> {
    ctx.store
        .as_deref()
        .ok_or_else(|| Error::Command("施工需要世界账本".into()))
}

pub(crate) fn district_id(name: &str) -> Result<String> {
    let id = sanitize_bus_id(name)?;
    Ok(if id.starts_with("bus-") {
        id
    } else {
        format!("bus-{id}")
    })
}

pub(crate) fn lease(
    ctx: &LogisticsContext,
    bus: &BusManager,
    layout: Option<&Layout>,
) -> Result<DistrictLease> {
    lease_in(ctx, &ctx.active_district_id(), bus, layout)
}

/// `lease` for a named district rather than the active one.
pub(crate) fn lease_in(
    ctx: &LogisticsContext,
    id: &str,
    bus: &BusManager,
    layout: Option<&Layout>,
) -> Result<DistrictLease> {
    let store = store(ctx)?;
    let surface = ctx.surface();
    let id = id.to_string();
    let s = &bus.state;
    let default = initial_bus_bounds(&surface, (s.x0, s.b));
    store.with_snapshot(Some(&surface), |snapshot| {
        let existing = snapshot.spatial.districts.get(&id);
        let mut bounds = existing.map_or(default, |d| d.bounds);
        if existing.is_none() && canonical_planet(&surface) == "nauvis" && id != "bus-main" {
            let end = s.x0 + crate::logistics::reserve::width(&id);
            let projected = BoxI::new(default.x0, default.y0, end, default.y1).expanded(4);
            if let Some(b) = crate::logistics::reserve::creation_obstacles(snapshot, &id)
                .into_iter().find(|b| b.overlaps(&projected)) {
                return Err(Error::Command(format!("工业区 {id} 向东扩到 x={end} 会撞上 {b:?}，请更换位置")));
            }
        }
        if let Some(layout) = layout {
            let (_, _, right, _) = layout.bbox();
            if right > bounds.x1 {
                bounds = grow_east(bounds, right, &east_obstacles(snapshot, &id))
                    .map_err(|why| Error::Command(format!("工业区 {id} 东侧无法扩到 {right}：{why}")))?;
            }
        }
        let mut ports = extract_legacy_ports(&id, &bus.to_value(), &bounds);
        let mut metadata = existing.map(|d| d.metadata.clone()).unwrap_or_default();
        if let Some(existing) = existing {
            for port in &mut ports {
                if let Some(previous) = existing.ports.iter().find(|p| p.port_id == port.port_id) {
                    port.connected_by = previous.connected_by.clone();
                }
            }
            ports.extend(
                existing
                    .ports
                    .iter()
                    .filter(|p| !p.port_id.starts_with(&format!("dist:{id}:")))
                    .cloned(),
            );
        }
        metadata.insert(
            "bus_id".into(),
            json!(id.strip_prefix("bus-").unwrap_or(&id)),
        );
        metadata.insert("origin".into(), json!([s.x0, s.b]));
        metadata.insert("belt".into(), json!(s.belt_now()));
        metadata.insert("lanes".into(), json!(s.lanes.len()));
        if canonical_planet(&surface) == "nauvis" && (existing.is_none() || metadata.contains_key("east_reserve")) {
            crate::logistics::reserve::update(&mut metadata, existing.is_none(),bounds,s.x0,&east_obstacles(snapshot,&id));
        }
        Ok(DistrictLease {
            district_id: id,
            kind: "bus".into(),
            bounds,
            ports,
            allow_internal_traversal: true,
            metadata,
        })
    })?
}

fn initial_bus_width(surface: &str) -> i64 {
    if canonical_planet(surface) == "fulgora" { 96 } else { 240 }
}

fn initial_bus_bounds(surface: &str, (x, y): Tile) -> BoxI {
    if canonical_planet(surface) == "fulgora" {
        let left = x - 6;
        return BoxI::new(left, y - 26, left + initial_bus_width(surface), y + 28);
    }
    let left = x - 12;
    BoxI::new(left, y - 36, left + initial_bus_width(surface), y + 60)
}

/// Occupancy that blocks an eastward lease extension. Managed belts and pipes,
/// another district's included, stay subject to tile-by-tile placement checks.
fn east_obstacles(snapshot: &crate::world::WorldSnapshot, id: &str) -> Vec<BoxI> {
    let traversable = snapshot.spatial.districts.get(id).is_some_and(|lease| lease.allow_internal_traversal);
    let passable_corridors = snapshot.spatial.corridors.values()
        .filter(|corridor| is_managed_belt(corridor) || (traversable && is_managed_pipe(corridor)))
        .map(|corridor| corridor.corridor_id.clone())
        .collect::<Vec<_>>();
    let mut obstacles=snapshot.spatial_registry().query_obstacles(None, &[id.to_string()], &passable_corridors, true, true);
    obstacles.extend(crate::logistics::reserve::pending(snapshot, Some(id)));
    obstacles
}

/// A pipeline this program laid for any of its districts. The bus bridges it and
/// modules go around it, whichever district it feeds.
pub(super) fn is_managed_pipe(corridor: &CorridorLease) -> bool {
    corridor.kind == "pipe_trunk"
        && corridor.corridor_id.starts_with("cor:pipe:")
        && corridor.metadata.get("district_id").is_some_and(Json::is_string)
        && corridor.metadata.get("connector_id").and_then(Json::as_str) == Some(corridor.corridor_id.as_str())
}

/// Whether district `id` has room east for new modules `widths` wide with module
/// rows `depth` deep: they fit around what already stands there without a long
/// detour around buildings and unfillable terrain, and the lease can grow to where
/// they end.
/// `Err` names what is in the way, as placement would find once it reached it.
pub(crate) fn room_east(
    ctx: &LogisticsContext,
    id: &str,
    bus: &BusState,
    widths: &[i64],
    depth: i64,
) -> Result<std::result::Result<(), String>> {
    let default = initial_bus_bounds(&ctx.surface(), (bus.x0, bus.b));
    let start = projected_end(bus, &[]);
    let clean = projected_end(bus, widths);
    let wet = super::terrain::wet_slot_spans(ctx, bus, start, clean + MAX_DETOUR + 1, depth)?;
    let fitted = store(ctx)?.with_snapshot(Some(&ctx.surface()), |snapshot| {
        let right = fit_east(snapshot, bus, widths, depth, &wet)? + 2;
        let bounds = snapshot.spatial.districts.get(id).map_or(default, |d| d.bounds);
        if right > bounds.x1 {
            grow_east(bounds, right, &east_obstacles(snapshot, id))
                .map_err(|why| format!("要往东扩到 x={right}，{why}"))?;
        }
        Ok(right)
    })?;
    let right = match fitted {
        Ok(right) => right,
        Err(why) => return Ok(Err(why)),
    };
    if let Some(why) = super::terrain::nests_near(ctx, bus, start, right, depth)? {
        return Ok(Err(why));
    }
    if right > clean + 2 {
        if let Some(patch) = wet.iter().find(|patch| patch.columns.0 < right - 2) {
            crate::log_warn!("fai.placement", "工业区 {id} 为绕过湿地预留到 x={right}：{}", patch.reason);
        }
    }
    Ok(Ok(()))
}

/// Whether the lease can reach where modules `widths` wide end with nothing in their
/// way. Placement needs at least that much, so `Err` means they cannot all be built,
/// while `room_east` may also turn down a plan that a longer detour would have saved.
pub(crate) fn lease_east(
    ctx: &LogisticsContext, id: &str, bus: &BusState, widths: &[i64],
) -> Result<std::result::Result<(), String>> {
    let default = initial_bus_bounds(&ctx.surface(), (bus.x0, bus.b));
    let right = projected_end(bus, widths);
    store(ctx)?.with_snapshot(Some(&ctx.surface()), |snapshot| {
        let bounds = snapshot.spatial.districts.get(id).map_or(default, |d| d.bounds);
        if right <= bounds.x1 {
            return Ok(());
        }
        grow_east(bounds, right, &east_obstacles(snapshot, id)).map(drop)
            .map_err(|why| format!("要往东扩到 x={right}，{why}"))
    })
}

/// The bus's east end once modules `widths` wide are added in order, each in the
/// first gap between existing modules that holds it and otherwise past the end,
/// the way placement fills `free_slots` before `next_slot_x`.
pub(crate) fn projected_end(bus: &BusState, widths: &[i64]) -> i64 {
    projected_end_around(bus, widths, &[])
}

/// `projected_end` with the spans in `standing` also off limits to new modules.
fn projected_end_around(bus: &BusState, widths: &[i64], standing: &[(i64, i64)]) -> i64 {
    let mut occupied: Vec<_> = bus.modules.iter().map(|m| (m.x, m.x + m.width)).collect();
    occupied.extend(bus.reserved.iter().copied());
    project_batch(bus, &mut occupied, widths, standing)
}

/// Retain the projected modules for the next batch, but not temporary terrain spans.
pub(super) fn project_batch(
    bus: &BusState, occupied: &mut Vec<(i64, i64)>, widths: &[i64], standing: &[(i64, i64)],
) -> i64 {
    let gap = bus.slot_gap;
    let mut end = occupied.iter().map(|&(_, b)| b).max().unwrap_or(bus.x0 + 4);
    let mut taken = Vec::with_capacity(occupied.len() + standing.len() + widths.len());
    taken.extend_from_slice(occupied);
    taken.extend_from_slice(standing);
    for &width in widths {
        taken.sort_unstable();
        let mut start = bus.x0 + 4;
        let mut hole = None;
        for &(a, b) in &taken {
            if start + width + gap <= a {
                hole = Some(start);
                break;
            }
            start = start.max(b + gap);
        }
        let x = hole.unwrap_or(start);
        taken.push((x, x + width));
        occupied.push((x, x + width));
        end = end.max(x + width);
    }
    end
}

/// Most new modules may be pushed east around what stands in their way before the
/// district counts as full.
pub(super) const MAX_DETOUR: i64 = 64;

/// Widest pipe run the bus lanes jump with the shortest underground belt.
const BRIDGED_PIPE_WIDTH: i64 = 4;

/// Where the bus ends once modules `widths` wide go east of its last module around
/// what already stands there, or why that would take more than `MAX_DETOUR` tiles.
fn fit_east(
    snap: &crate::world::WorldSnapshot, bus: &BusState, widths: &[i64], depth: i64, wet: &[WetSlotSpan],
) -> std::result::Result<i64, String> {
    let clean = projected_end(bus, widths);
    let start = projected_end(bus, &[]);
    let mut found = standing(snap, bus, start, clean + MAX_DETOUR + 1, depth);
    found.spans.extend(wet.iter().map(|patch| patch.columns));
    let right = projected_end_around(bus, widths, &found.spans);
    if right - clean <= MAX_DETOUR {
        return Ok(right);
    }
    if let Some(patch) = wet.iter().find(|patch| patch.columns.0 < right) {
        return Err(format!(
            "{}，{} 个新模块要绕到 x={right}，超过 {MAX_DETOUR} 格绕行上限",
            patch.reason, widths.len()
        ));
    }
    Err(format!(
        "x={} 往东已经有 {} 个建筑挡着（{}），{} 个新模块得绕到 x={right} 以外，多半是矿场、防御墙或别的产线",
        found.first, found.count, found.names.join("、"), widths.len()
    ))
}

struct Standing {
    spans: Vec<(i64, i64)>,
    count: usize,
    first: i64,
    names: Vec<String>,
}

/// What stands from x0 to x1 where the bus would grow: on the module rows `depth`
/// deep anything a module cannot overlap (a crossing belt included), and on the
/// rows of the trunk and two new lanes anything the trunk cannot bridge, which ends
/// the bus there. Poles (placement moves them), up to `MAX_OPENED_WALLS` wall tiles
/// (placement opens them) and managed pipes the lanes can jump do not count.
fn standing(snap: &crate::world::WorldSnapshot, bus: &BusState, x0: i64, x1: i64, depth: i64) -> Standing {
    let geom = bus.geom();
    let slot = geom.slot_y();
    let rows = BoxI::new(x0, slot, x1, slot + depth.max(1));
    let trunk = BoxI::new(x0, geom.north_edge(bus.rows() + 2) - 1, x1, slot);
    let belt = |name: &str| ["transport-belt", "underground-belt", "splitter", "loader"].iter().any(|b| name.contains(b));
    let wall = |name: &str| matches!(name, "stone-wall" | "gate");
    let jumped: Vec<BoxI> = snap.spatial.corridors.values()
        .filter(|corridor| is_managed_pipe(corridor))
        .flat_map(|corridor| corridor.boxes.iter().copied())
        .filter(|b| b.width() <= BRIDGED_PIPE_WIDTH && b.overlaps(&trunk))
        .collect();
    let bridged = |name: &str, at: BoxI| name.starts_with("pipe") && jumped.iter().any(|b| b.overlaps(&at));
    let inside: Vec<_> = snap.assets.assets.values()
        .filter(|a| !a.name.ends_with("electric-pole") && a.name != "substation")
        .filter_map(|a| {
            let at = BoxI::new(a.x, a.y, a.x + a.w, a.y + a.h);
            if at.overlaps(&rows) {
                Some((a, false))
            } else {
                (at.overlaps(&trunk) && !belt(&a.name) && !bridged(&a.name, at)).then_some((a, true))
            }
        })
        .collect();
    let walls = inside.iter().filter(|(a, _)| wall(&a.name)).count();
    let kept: Vec<_> = inside.into_iter().filter(|(a, _)| walls > MAX_OPENED_WALLS || !wall(&a.name)).collect();
    let mut spans: Vec<(i64, i64)> = kept.iter()
        .map(|(a, on_trunk)| (a.x, if *on_trunk { x1 } else { a.x + a.w }))
        .collect();
    spans.sort_unstable();
    let mut counts: IndexMap<&str, usize> = IndexMap::new();
    for (a, _) in &kept {
        *counts.entry(a.name.as_str()).or_default() += 1;
    }
    counts.sort_by(|_, a, _, b| b.cmp(a));
    Standing {
        first: spans.first().map_or(x0, |s| s.0),
        count: kept.len(),
        names: counts.keys().take(4).map(|n| n.to_string()).collect(),
        spans,
    }
}

pub(super) fn is_managed_belt(corridor: &crate::world::CorridorLease) -> bool {
    corridor.kind == "belt_trunk"
        && corridor.corridor_id.starts_with("cor:belt:")
        && corridor.metadata.get("connector_id").and_then(Json::as_str)
            == Some(corridor.corridor_id.as_str())
}

/// Extend `bounds` east to hold a layout ending at `right`, plus a margin. Only the new
/// strip is checked against `obstacles`: the ground already leased stays leased, so a
/// player building put down inside the district later does not freeze it (the world
/// ledger applies the same rule when the grown lease is committed).
fn grow_east(bounds: BoxI, right: i64, obstacles: &[BoxI]) -> std::result::Result<BoxI, String> {
    let required = BoxI::new(bounds.x1, bounds.y0, right, bounds.y1);
    if let Some(b) = obstacles.iter().find(|b| b.overlaps(&required)) {
        return Err(format!("被占用区 [{}, {}, {}, {}] 挡住", b.x0, b.y0, b.x1, b.y1));
    }
    let wanted = right.saturating_add(8);
    let padding = BoxI::new(right, bounds.y0, wanted, bounds.y1);
    let end = obstacles.iter().filter(|b| b.overlaps(&padding))
        .map(|b| b.x0).fold(wanted, i64::min);
    Ok(BoxI::new(bounds.x0, bounds.y0, end, bounds.y1))
}

pub(crate) fn bus_delta(
    ctx: &LogisticsContext,
    bus: &BusManager,
    new_lease: DistrictLease,
    tx: &mut WorldTransaction,
) -> Result<()> {
    let id = new_lease.district_id.clone();
    let previous = store(ctx)?.with_snapshot(Some(&ctx.surface()), |snapshot| {
        snapshot.district_data.get(&id).cloned()
    })?;
    let mut data = previous.clone().unwrap_or_else(|| json!({}));
    tx.expected_district_data.insert(id.clone(), previous);
    data["bus_state"] = bus.to_value();
    tx.lease_districts.push(new_lease);
    tx.district_data_updates.insert(id, data);
    Ok(())
}

fn plans_nauvis_district(id: &str, surface: &str) -> bool {
    super::district_plan::IDS.contains(&id) && canonical_planet(surface) == "nauvis"
}

pub(crate) fn init(
    ctx: &LogisticsContext,
    origin: Option<Tile>,
    lanes: &[String],
    supply: &IndexMap<String, f64>,
    belt: Option<&str>,
) -> Result<Json> {
    init_sized(ctx, origin, lanes, supply, belt, None, None)
}

/// `init` that only accepts a site with `width` free tiles east of the bus origin.
pub(crate) fn init_sized(
    ctx: &LogisticsContext,
    origin: Option<Tile>,
    lanes: &[String],
    supply: &IndexMap<String, f64>,
    belt: Option<&str>,
    width: Option<i64>,
    depth: Option<i64>,
) -> Result<Json> {
    let store = store(ctx)?;
    let surface = ctx.surface();
    let id = ctx.active_district_id();
    if ctx.bus_state(None).is_some_and(|s| !s.modules.is_empty()) {
        return Err(Error::Command(format!("工业区 {id} 已有产线")));
    }
    let data = ctx.data();
    let tech = ctx.tech();
    let belt = belt
        .map(str::to_owned)
        .unwrap_or_else(|| tech.best("belt", &data, None));
    let planned = if plans_nauvis_district(&id, &surface) {
        super::district_plan::origin(ctx,store,&surface,&id)?
    } else { None };
    if origin.is_some() && planned.is_some() && origin != planned {
        return Err(Error::Command(format!("工业区 {id} 已规划在 {planned:?}，指定位置与规划不符")));
    }
    if planned.is_some() {
        let reserved = crate::logistics::reserve::width(&id);
        if width.is_some_and(|width| width > reserved) || depth.is_some_and(|depth| depth > 60) {
            return Err(Error::Command(format!(
                "工业区 {id} 的规划用地宽 {reserved} 格、深 60 格，放不下要求的 width 或 depth，请把计划拆小"
            )));
        }
    }
    let (x, y) = match origin.or(planned) {
        Some(origin) => origin,
        None => auto_origin(ctx, store, &surface, &id, width, depth)?,
    };
    let planet = canonical_planet(&surface);
    let slot_gap = if matches!(planet.as_str(), "fulgora" | "vulcanus") { 2 } else { 4 };
    let is_aquilo = planet == "aquilo";
    let mut bm = BusManager::create(
        x,
        y,
        lanes,
        &belt,
        if is_aquilo { 8 } else { 6 },
        slot_gap,
        &tech.best("pole", &data, None),
        supply,
        data,
        true,
    )?;
    if is_aquilo {
        bm.state.aquilo_heat = true;
    }
    let mut l = lease(ctx, &bm, None)?;
    if origin.is_some() && canonical_planet(&surface) == "fulgora" && l.ports.is_empty()
        && store.with_snapshot(Some(&surface), |snapshot| {
            !snapshot.assets.assets.values().any(|asset| asset.district_id == id)
        })?
    {
        l.bounds = initial_bus_bounds(&surface, (x, y));
    }
    let mut tx = WorldTransaction::new(format!("init_bus:{id}"));
    bus_delta(ctx, &bm, l, &mut tx)?;
    tx.set_active_district = Some(id);
    store.commit_tx(&tx, Some(&surface))?;
    let g = bm.state.geom();
    Ok(
        json!({"origin":[x,y],"belt":belt,"lanes":lanes,"slot_y":g.slot_y(),"north_edge":g.north_edge((lanes.len() as i64).max(1))}),
    )
}

fn projected_width(id: &str, current: i64) -> i64 {
    // Leases begin twelve tiles west of the bus origin.
    current.max(crate::logistics::reserve::width(id) + 12)
}

fn auto_origin(
    ctx: &LogisticsContext, store: &WorldStore, surface: &str, id: &str, width: Option<i64>, depth: Option<i64>,
) -> Result<Tile> {
    let (zones, _) = ctx.zones()?;
    let (x, y) = zones
        .first()
        .map(|&(a, b, c, d)| ((a + c) / 2.0, (b + d) / 2.0))
        .unwrap_or_else(|| ctx.perception.agent_center(Some(surface), (0.0, 0.0)));
    let center = (x.round() as i64, y.round() as i64);
    let planet = canonical_planet(surface);
    let project = planet == "nauvis" && id != "bus-main";
    let obstacles = store.with_snapshot(Some(surface), |snapshot| {
        if project {
            crate::logistics::reserve::creation_obstacles(snapshot, id)
        } else {
            snapshot.spatial_registry().query_obstacles(None, &[id.into()], &[], true, true)
        }
    })?;
    let is_nauvis_main = planet == "nauvis" && id == "bus-main";
    let starter_power_center: Option<Tile> = if is_nauvis_main && zones.is_empty() {
        store.with_snapshot(Some(surface), |snapshot| {
            let pt = snapshot.district_data.get("bootstrap")?.get("power_center")?;
            Some((pt[0].as_f64()?.round() as i64, pt[1].as_f64()?.round() as i64))
        })?
    } else {
        None
    };
    let existing_fulgora_bus: Option<Tile> = if planet == "fulgora" {
        store.with_snapshot(Some(surface), |snapshot| {
            snapshot
                .district_data
                .iter()
                .filter(|(did, _)| did.as_str() != id)
                .filter_map(|(_, blob)| {
                    let bus: BusState = serde_json::from_value(blob.get("bus_state")?.clone()).ok()?;
                    Some((bus.end_x.max(bus.x0), bus.b))
                })
                .next()
        })?
    } else {
        None
    };
    let center = existing_fulgora_bus.or(starter_power_center).unwrap_or(center);
    // (width, north, south, allow_ore): for large Nauvis/Vulcanus districts, prefer wide
    // obstacle- and water-free corridors (allowing spare ore tiles if no ore-free wide plain
    // exists) before shrinking into a narrow pocket trapped by lakes or existing belts.
    // For Nauvis starter `bus-main`, keep the initial bus near the starter steam plant so
    // `bootstrap_starter` wiring and early mining belts stay short.
    let sizes: &[(usize, usize, usize, bool)] = match planet.as_str() {
        "fulgora" if existing_fulgora_bus.is_some() => &[
            (120, 16, 22, false), (120, 14, 22, true),
            (100, 14, 22, false), (100, 14, 22, true),
            (80, 12, 22, false), (80, 12, 22, true),
            (64, 10, 22, false), (64, 10, 22, true),
        ],
        "fulgora" => &[
            (220, 26, 26, false), (220, 22, 22, false), (220, 22, 22, true),
            (200, 26, 24, false), (200, 22, 22, false), (200, 22, 22, true),
            (180, 26, 24, false), (180, 22, 22, false), (180, 22, 22, true),
            (160, 26, 22, false), (160, 22, 22, false), (160, 22, 22, true),
            (140, 26, 22, false), (140, 22, 22, false), (140, 22, 22, true),
            (120, 24, 22, false), (110, 18, 22, false), (80, 12, 22, false),
        ],
        "gleba" => &[(160, 20, 60, false), (120, 20, 36, false), (80, 16, 28, false), (48, 12, 20, false)],
        "aquilo" => &[(160, 20, 60, false), (120, 20, 36, false), (80, 16, 28, false), (48, 12, 20, false), (24, 8, 16, false)],
        "vulcanus" => &[
            (360, 36, 60, false), (360, 36, 60, true),
            (280, 30, 34, false), (280, 30, 34, true),
            (260, 28, 32, false), (260, 28, 32, true),
            (240, 28, 30, false), (240, 28, 30, true),
            (200, 26, 28, false), (200, 26, 28, true),
            (180, 22, 26, false), (180, 22, 26, true),
            (160, 18, 26, true),
            (120, 16, 24, true), (96, 14, 22, true),
        ],
        "nauvis" if is_nauvis_main => &[
            (280, 36, 60, false), (280, 36, 60, true),
            (200, 36, 60, false), (200, 36, 60, true),
            (160, 20, 60, false), (160, 20, 60, true),
        ],
        _ => &[
            (640, 36, 60, false), (640, 36, 60, true),
            (560, 36, 60, false), (560, 36, 60, true),
            (420, 36, 60, false), (420, 36, 60, true),
            (300, 36, 60, false), (300, 36, 60, true),
            (160, 36, 60, false),
        ],
    };
    let sized;
    let sizes = match (width, depth) {
        (None, None) => sizes,
        (width, depth) => {
            let mut strips = Vec::new();
            for &(default, north, south, allow_ore) in sizes {
                let south = depth.map_or(south, |depth| south.max(depth as usize));
                let strip = (width.map_or(default, |width| width as usize), north, south, allow_ore);
                // A plan that states its depth is a whole factory, whose lanes need room as well.
                if depth.is_some() && north < 20 {
                    continue;
                }
                if !strips.contains(&strip) {
                    strips.push(strip);
                }
            }
            sized = strips;
            sized.as_slice()
        }
    };
    let prefer_full_rank = width.is_some() || (matches!(planet.as_str(), "nauvis" | "vulcanus") && !is_nauvis_main)
        || (planet == "fulgora" && existing_fulgora_bus.is_none());
    let windows: &[i64] = match planet.as_str() {
        "nauvis" if is_nauvis_main => &[256, 512, 1024],
        "nauvis" => &[1024, 1536],
        "vulcanus" => &[512, 768, 1024, 1536],
        _ => &[256, 512, 1024],
    };
    let can_overlay_ice = planet == "aquilo" && ctx.tech().recipe_enabled("concrete");
    let mut fallback = None;
    let mut widest = None;
    for &size in windows {
        let (x, y) = (center.0 - size / 2, center.1 - size / 2);
        let mut grid = ctx.scan_grid(x, y, x + size, y + size)?;
        if can_overlay_ice {
            for tile in grid.cells.iter_mut().filter(|tile| **tile == b'M') {
                *tile = b'.';
            }
        }
        for (rank, &(w, n, s, allow_ore)) in sizes.iter().enumerate() {
            if fallback.is_some_and(|(best_rank, _)| rank >= best_rank) {
                break;
            }
            let lease_w = initial_bus_width(surface).max(w as i64);
            let lease_w = if project { projected_width(id, lease_w) } else { lease_w };
            let lease_w = width.map_or(lease_w, |width| lease_w.max(width + 12));
            let found = if allow_ore {
                nearest_site_matching(&grid, center, (w, n, s), &obstacles, lease_w, is_free_ch)
            } else {
                nearest_site(&grid, center, (w, n, s), &obstacles, lease_w)
            };
            if let Some(at) = found {
                let at = if is_nauvis_main {
                    crate::logistics::reserve::nearby(at,&grid,(w,n,s),allow_ore,&obstacles,is_nauvis_main)
                } else { at };
                if rank == 0 || !prefer_full_rank {
                    return Ok(at);
                }
                fallback = Some((rank, at));
                break;
            }
        }
        widest = Some(grid);
    }
    if let Some((_, at)) = fallback {
        return Ok(at);
    }
    // No clear ground of the asked size, but cliffs only cost explosives. Modules may have
    // to skip past some of them, so a site with the room for that comes first.
    if let Some(grid) = widest.filter(|_| {
        (width.is_some() || depth.is_some()) && planet == "vulcanus" && ctx.tech().recipe_enabled("cliff-explosives")
    }) {
        let cliffs = cell_sums(&grid, |cell| cell == b'X');
        for spare in [MAX_DETOUR, 0] {
            for &(w, n, s, allow_ore) in sizes {
                let w = w + spare as usize;
                let lease_w = initial_bus_width(surface).max(w as i64 + 12);
                let free = |c| c == b'X' || if allow_ore { is_free_ch(c) } else { is_site_free_ch(c) };
                if let Some(at) = best_site(&grid, center, (w, n, s), &obstacles, lease_w, free, Some(&cliffs)) {
                    return Ok(at);
                }
            }
        }
    }
    if let Some(width) = width {
        let depth = depth.map(|depth| format!("、{depth} 格深")).unwrap_or_default();
        return Err(Error::Command(format!(
            "在 ({}, {}) 附近找不到连续 {width} 格宽{depth}的空地，请减小 width 或把计划拆小", center.0, center.1
        )));
    }
    if project {
        let width = crate::logistics::reserve::width(id);
        return Err(Error::Command(format!("工业区 {id} 在 {center:?} 附近找不到可建干地且向东 {width} 格避开已有区、预留和固定设施的位置")));
    }
    Err(Error::Command(format!(
        "在 ({}, {}) 附近找不到可向东扩建的干地，请指定工业区原点",
        center.0, center.1
    )))
}

pub(super) fn stage_mall_bus(ctx: &LogisticsContext) -> Result<(BusManager, WorldTransaction)> {
    const WIDTH: i64 = 400;
    let store = store(ctx)?;
    let surface = ctx.surface();
    let id = ctx.active_district_id();
    let (zones, banned) = ctx.zones()?;
    let (x, y) = zones
        .first()
        .map(|&(a, b, c, d)| ((a + c) / 2.0, (b + d) / 2.0))
        .unwrap_or_else(|| ctx.perception.agent_center(Some(&surface), (0.0, 0.0)));
    let center = (x.round() as i64, y.round() as i64);
    let mut obstacles = store.with_snapshot(Some(&surface), |snapshot| {
        let mut obstacles=snapshot.spatial_registry().query_obstacles(None, &[], &[], true, true);
        obstacles.extend(crate::logistics::reserve::pending(snapshot,None));
        obstacles
    })?;
    obstacles.extend(banned.into_iter().map(|(x0, y0, x1, y1)| {
        BoxI::new(x0.floor() as i64, y0.floor() as i64, x1.ceil() as i64, y1.ceil() as i64)
    }));
    let mut origin = None;
    for size in [512, 768, 1024] {
        let (x, y) = (center.0 - size / 2, center.1 - size / 2);
        let grid = ctx.scan_grid(x, y, x + size, y + size)?;
        origin = nearest_site(&grid, center, (384, 24, 38), &obstacles, WIDTH);
        if origin.is_some() {
            break;
        }
    }
    let (x, y) = origin.ok_or_else(|| Error::Command(
        "附近找不到可建 400 格宽总线建材街的独立领地".into()
    ))?;
    let data = ctx.data();
    let tech = ctx.tech();
    let bus = BusManager::create(
        x, y, &[], &tech.best("belt", &data, None), 6, 4,
        &tech.best("pole", &data, None), &IndexMap::new(), data, true,
    )?;
    let mut district = lease(ctx, &bus, None)?;
    district.bounds = BoxI::new(x - 12, y - 36, x + WIDTH - 12, y + 60);
    let mut tx = WorldTransaction::new(format!("plan_mall:{id}"));
    bus_delta(ctx, &bus, district, &mut tx)?;
    Ok((bus, tx))
}

fn nearest_site(
    grid: &Grid,
    center: Tile,
    footprint: (usize, usize, usize),
    obstacles: &[BoxI],
    lease_width: i64,
) -> Option<Tile> {
    nearest_site_matching(grid, center, footprint, obstacles, lease_width, is_site_free_ch)
}

fn nearest_site_matching(
    grid: &Grid,
    center: Tile,
    (width, north, south): (usize, usize, usize),
    obstacles: &[BoxI],
    lease_width: i64,
    cell_free: impl Fn(u8) -> bool,
) -> Option<Tile> {
    best_site(grid, center, (width, north, south), obstacles, lease_width, cell_free, None)
}

/// Sums of the matching cells above and left of each corner.
fn cell_sums(grid: &Grid, matches: impl Fn(u8) -> bool) -> Vec<u32> {
    let stride = grid.w + 1;
    let mut sums = vec![0u32; stride * (grid.h + 1)];
    for (y, row) in grid.cells.chunks_exact(grid.w).enumerate() {
        let mut count = 0;
        for (x, &cell) in row.iter().enumerate() {
            count += u32::from(matches(cell));
            sums[(y + 1) * stride + x + 1] = sums[y * stride + x + 1] + count;
        }
    }
    sums
}

/// The nearest free site. With `cliffs`, each cliff tile in it counts as two tiles of distance.
fn best_site(
    grid: &Grid,
    center: Tile,
    (width, north, south): (usize, usize, usize),
    obstacles: &[BoxI],
    lease_width: i64,
    cell_free: impl Fn(u8) -> bool,
    cliffs: Option<&[u32]>,
) -> Option<Tile> {
    let height = north.saturating_add(south);
    if grid.w == 0 || grid.h == 0 || grid.h < height || grid.w < width {
        return None;
    }
    let stride = grid.w + 1;
    let blocked = cell_sums(grid, |cell| !cell_free(cell));
    let mut best = None;
    for y in (0..=grid.h - height).step_by(2) {
        for x in (0..=grid.w - width).step_by(2) {
            let inside = |sums: &[u32]| {
                let at = |x, y| sums[y * stride + x];
                at(x + width, y + height) + at(x, y) - at(x + width, y) - at(x, y + height)
            };
            if inside(&blocked) != 0 {
                continue;
            }
            let (bx, by) = (grid.x0 + x as i64, grid.y0 + (y + north) as i64);
            let lease = BoxI::new(bx - 12, by - 36, bx + lease_width - 12, by + 60).expanded(4);
            if obstacles.iter().any(|b| b.overlaps(&lease)) {
                continue;
            }
            let distance = (bx + width as i64 / 2 - center.0).pow(2) + (by - center.1).pow(2);
            let score = (distance as f64).sqrt() + 2.0 * f64::from(cliffs.map_or(0, inside));
            if best.is_none_or(|(distance, _)| score < distance) {
                best = Some((score, (bx, by)));
            }
        }
    }
    best.map(|(_, at)| at)
}

pub(crate) fn select(
    ctx: &LogisticsContext,
    product: &str,
    packs: &[String],
    reuse: bool,
) -> String {
    let active = ctx.active_district_id();
    if !reuse {
        return active;
    }
    let data = ctx.data();
    let surface = ctx.surface();
    let imports: HashSet<&str> = packs.iter().map(String::as_str).filter(|&pack| {
        !data.recipes.values().any(|recipe| {
            recipe.products.iter().any(|item| item.name == pack)
                && data.recipe_allowed_on(&recipe.name, &surface)
        })
    }).collect();
    let score = |snap: &crate::world::WorldSnapshot, id: &str, blob: &Json| -> Option<_> {
        let bus: BusState = serde_json::from_value(blob.get("bus_state")?.clone()).ok()?;
        if !has_room(snap, id, &bus) {
            return None;
        }
        let (imported, supplied) = research_supply_score(&bus, packs, &imports);
        let ordinary = bus
            .lanes
            .iter()
            .filter(|lane| lane.item != product && lane.supply > lane.demand && !lane.has_key())
            .count() as i64;
        Some(((imported, supplied, ordinary, id == active), id.to_owned(), bus))
    };
    let mut ranked = ctx.with_snap(|snap| {
        snap.district_data
            .iter()
            .filter_map(|(id, blob)| score(snap, id, blob))
            .collect::<Vec<_>>()
    })
    .unwrap_or_default();
    ranked.sort_by(|a, b| b.0.cmp(&a.0));
    // Terrain needs a scan, so only the best few are checked, best first. With no
    // district left that has room, the active one gets the plan and its room check
    // tells the agent to open a new district.
    ranked.into_iter().take(MAX_TERRAIN_CHECKS)
        .find(|(_, id, bus)| dry_room(ctx, id, bus))
        .map_or(active, |(_, id, _)| id)
}

/// Candidates `select` scans the terrain of before falling back to the active district.
const MAX_TERRAIN_CHECKS: usize = 4;

/// Check whether the candidate can place a typical module within its lease and
/// clear of wet terrain and nests. A failed reading leaves its ranking intact.
fn dry_room(ctx: &LogisticsContext, id: &str, bus: &BusState) -> bool {
    !matches!(room_east(ctx, id, bus, &[MIN_FREE_EAST - bus.slot_gap], MODULE_DEPTH), Ok(Err(_)))
}

/// Rows south of the corridor that `select` checks for water: a typical module's depth.
const MODULE_DEPTH: i64 = 12;

/// Room east of the last module a district must still be able to lease before
/// `select` sends a new plan there: about one lab chain or two ordinary modules.
const MIN_FREE_EAST: i64 = 48;

/// Whether district `id` could still grow `MIN_FREE_EAST` past its last module. A
/// district wedged against a neighbour fails every plan at its first new module.
fn has_room(snap: &crate::world::WorldSnapshot, id: &str, bus: &BusState) -> bool {
    let Some(bounds) = snap.spatial.districts.get(id).map(|d| d.bounds) else {
        return true;
    };
    match fit_east(snap, bus, &[MIN_FREE_EAST - bus.slot_gap], MODULE_DEPTH, &[]) {
        Ok(right) => right <= bounds.x1 || grow_east(bounds, right, &east_obstacles(snap, id)).is_ok(),
        Err(_) => false,
    }
}

/// Wall tiles placement may open for one module (placement::MAX_OPENED_WALL_TILES).
const MAX_OPENED_WALLS: usize = 8;

fn research_supply_score(bus: &BusState, packs: &[String], imports: &HashSet<&str>) -> (usize, usize) {
    let available = packs.iter().filter(|pack| {
        bus.lanes.iter().any(|lane| &lane.item == *pack && lane.supply > lane.demand && !lane.has_key())
    });
    available.fold((0, 0), |(imported, total), pack| {
        let extra = if imports.contains(pack.as_str()) { 1 } else { 0 };
        (imported + extra, total + 1)
    })
}

pub(crate) fn map(value: Json) -> Map {
    crate::world::store::map_from(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_initial_nauvis_districts_enter_the_joint_planner() {
        for id in super::super::district_plan::IDS {
            assert!(plans_nauvis_district(id, "nauvis"));
            assert!(!plans_nauvis_district(id, "gleba"));
        }
        for id in ["bus-main", "bus-late-utility", "bus-unknown"] {
            assert!(!plans_nauvis_district(id, "nauvis"));
        }
    }

    #[test]
    fn research_prefers_a_district_with_usable_imported_science() {
        let packs: Vec<String> = ["automation-science-pack", "chemical-science-pack", "space-science-pack"]
            .into_iter().map(str::to_owned).collect();
        let imports = HashSet::from(["space-science-pack"]);
        let data = crate::rules::gamedata::bundled_space_age();
        let make_bus = |items: &[String]| {
            BusManager::create(0, 0, items, "transport-belt", 6, 4, "small-electric-pole",
                &items.iter().map(|pack| (pack.clone(), 0.25)).collect(), data.clone(), false).unwrap()
        };
        let ordinary = make_bus(&packs[..2]);
        let orbital = make_bus(&packs[2..]);
        assert!(research_supply_score(&orbital.state, &packs, &imports)
            > research_supply_score(&ordinary.state, &packs, &imports));
    }

    #[test]
    fn district_grows_east_past_player_buildings_inside_it() {
        let bounds = BoxI::new(0, 0, 240, 96);
        // Safety margins around player buildings put down inside the district later.
        let inside = [BoxI::new(48, 38, 53, 43), BoxI::new(100, 0, 105, 3)];
        assert_eq!(grow_east(bounds, 300, &inside), Ok(BoxI::new(0, 0, 308, 96)));
        // One near the old east edge whose margin reaches into the new strip still blocks.
        assert!(grow_east(bounds, 300, &[BoxI::new(236, 0, 241, 3)]).is_err());
        // Something in the new strip still stops it, and the error says what.
        let blocker = BoxI::new(290, 10, 300, 20);
        let err = grow_east(bounds, 300, &[blocker]).unwrap_err();
        assert!(err.contains("290"), "{err}");
        // A neighbour that starts right where the grown district ends (half-open boxes).
        assert_eq!(
            grow_east(bounds, 300, &[BoxI::new(304, 0, 400, 96)]),
            Ok(BoxI::new(0, 0, 304, 96))
        );
        assert!(grow_east(bounds, 300, &[BoxI::new(308, 0, 400, 96)]).is_ok());
    }

    #[test]
    fn long_district_can_add_another_module_and_still_respects_adjoining_leases() {
        let bounds = BoxI::new(-43, 0, 917, 96);
        assert_eq!(grow_east(bounds, 930, &[]), Ok(BoxI::new(-43, 0, 938, 96)));
        let neighbor = BoxI::new(936, 0, 980, 96);
        assert_eq!(grow_east(bounds, 930, &[neighbor]), Ok(BoxI::new(-43, 0, 936, 96)));
        assert!(grow_east(bounds, 937, &[neighbor]).is_err());
    }

    #[test]
    fn extending_a_bus_can_enclose_managed_pipes_of_any_district_but_no_other_pipe_lease() {
        let mut snapshot = crate::world::WorldSnapshot::default();
        let id = "bus-orbit";
        let bounds = BoxI::new(0, 0, 240, 96);
        snapshot.spatial.districts.insert(id.into(), DistrictLease {
            district_id: id.into(), kind: "bus".into(), bounds, ports: vec![],
            allow_internal_traversal: true, metadata: Default::default(),
        });
        let pipe = "cor:pipe:oil";
        snapshot.spatial.corridors.insert(pipe.into(), crate::world::CorridorLease {
            corridor_id: pipe.into(), kind: "pipe_trunk".into(),
            boxes: vec![BoxI::new(240, 52, 242, 53)],
            metadata: map(json!({"connector_id":pipe,"district_id":id})),
        });
        assert_eq!(grow_east(bounds, 270, &east_obstacles(&snapshot, id)), Ok(BoxI::new(0, 0, 278, 96)));
        snapshot.spatial.corridors.get_mut(pipe).unwrap().metadata.insert("district_id".into(), json!("bus-oil"));
        assert_eq!(grow_east(bounds, 270, &east_obstacles(&snapshot, id)), Ok(BoxI::new(0, 0, 278, 96)));
        snapshot.spatial.corridors.get_mut(pipe).unwrap().metadata.shift_remove("connector_id");
        assert!(grow_east(bounds, 270, &east_obstacles(&snapshot, id)).is_err());
    }

    #[test]
    fn a_narrow_managed_pipe_across_the_trunk_does_not_end_the_bus() {
        let bus = BusState::new(0, 0);
        let slot = bus.geom().slot_y();
        let mut snap = crate::world::WorldSnapshot::default();
        // A crude line of another district dives under the trunk at x=20 and the module rows.
        for (i, y) in [slot - 3, slot - 2, slot + 1].into_iter().enumerate() {
            let row: crate::world::AssetRecord = serde_json::from_value(
                json!({"asset_id": format!("oil{i}"), "name": "pipe-to-ground", "x": 20, "y": y})).unwrap();
            snap.assets.assets.insert(row.asset_id.clone(), row);
        }
        assert!(fit_east(&snap, &bus, &[10, 10], 12, &[]).is_err());
        let pipe = "cor:pipe:p8:s2-chemical:in:crude-oil";
        snap.spatial.corridors.insert(pipe.into(), crate::world::CorridorLease {
            corridor_id: pipe.into(), kind: "pipe_trunk".into(),
            boxes: vec![BoxI::new(20, slot - 3, 21, slot - 1), BoxI::new(20, slot + 1, 21, slot + 2)],
            metadata: map(json!({"connector_id":pipe,"district_id":"bus-oil"})),
        });
        // The first module ends before the line, the second goes just past it.
        assert_eq!(fit_east(&snap, &bus, &[10, 10], 12, &[]), Ok(21 + bus.slot_gap + 10));
        snap.spatial.corridors.get_mut(pipe).unwrap().boxes = vec![BoxI::new(16, slot - 3, 21, slot - 1)];
        assert!(fit_east(&snap, &bus, &[10, 10], 12, &[]).is_err());
    }

    #[test]
    fn projected_end_fills_gaps_before_running_past_the_last_module() {
        let mut bus = BusState::new(0, 0);
        bus.slot_gap = 4;
        assert_eq!(projected_end(&bus, &[10, 6]), 4 + 10 + 4 + 6);
        let module = |x: i64, width: i64| crate::geometry::bus_layout::ModuleRec {
            id: format!("m{x}"), name: String::new(), kind: "module".into(), x, y: 0, width, height: 8,
            entities: vec![], ports: vec![], external: vec![], warnings: vec![], info: Default::default(),
        };
        // A 20-wide hole between x=4..10 and x=34..44 takes the 8-wide module;
        // the 12-wide one no longer fits next to it and goes past the end.
        bus.modules = vec![module(4, 6), module(34, 10)];
        assert_eq!(projected_end(&bus, &[8]), 44);
        assert_eq!(projected_end(&bus, &[8, 12]), 44 + 4 + 12);
    }

    #[test]
    fn new_modules_detour_around_what_stands_east_of_the_bus() {
        let bus = BusState::new(0, 0);
        let slot = bus.geom().slot_y();
        let asset = |name: &str, x: i64, y: i64, w: i64| -> crate::world::AssetRecord {
            serde_json::from_value(json!({"asset_id": format!("{name}:{x}:{y}"), "name": name, "x": x, "y": y, "w": w, "h": w})).unwrap()
        };
        let mut snap = crate::world::WorldSnapshot::default();
        assert_eq!(fit_east(&snap, &bus, &[10], 12, &[]), Ok(14));
        let mut put = |a: crate::world::AssetRecord| { snap.assets.assets.insert(a.asset_id.clone(), a); };
        // A belt crossing the module rows at x=8 pushes the module past it; a pole
        // and eight wall tiles placement clears do not.
        (0..12).for_each(|i| put(asset("transport-belt", 8, slot + i, 1)));
        put(asset("small-electric-pole", 30, slot + 1, 1));
        (0..8).for_each(|i| put(asset("stone-wall", 26, slot + i, 1)));
        // A drill on the trunk rows ends the bus at x=40.
        put(asset("electric-mining-drill", 40, slot - 3, 3));
        assert_eq!(fit_east(&snap, &bus, &[10], 12, &[]), Ok(23));
        let why = fit_east(&snap, &bus, &[10, 30], 12, &[]).unwrap_err();
        assert!(why.starts_with("x=8 往东") && why.contains("electric-mining-drill"), "{why}");
        let mut walled = snap.clone();
        walled.assets.assets.insert("w9".into(), asset("stone-wall", 27, slot, 1));
        assert!(fit_east(&walled, &bus, &[10], 12, &[]).unwrap_err().contains("stone-wall"));
    }

    #[test]
    fn modules_can_detour_around_three_columns_of_unfillable_water() {
        let bus = BusState::new(0, 0);
        let slot = bus.geom().slot_y();
        let mut grid = Grid::new(0, slot, 80, slot + 12);
        grid.cells.fill(b'.');
        grid.cells[8..11].fill(b'~');
        let wet = super::super::terrain::unfillable_spans(&grid, BoxI::new(0, slot, 80, slot + 12), "nauvis", |_| false);
        assert_eq!(wet.len(), 1);
        assert_eq!(wet[0].columns, (8, 11));
        assert_eq!(fit_east(&Default::default(), &bus, &[10], 12, &wet), Ok(25));
    }

    #[test]
    fn modules_reject_unfillable_lava_beyond_the_detour_limit() {
        let bus = BusState::new(0, 0);
        let slot = bus.geom().slot_y();
        let mut grid = Grid::new(0, slot, 80, slot + 12);
        grid.cells.fill(b'.');
        grid.cells[4..70].fill(b'L');
        let wet = super::super::terrain::unfillable_spans(&grid, BoxI::new(0, slot, 80, slot + 12), "vulcanus", |_| false);
        let why = fit_east(&Default::default(), &bus, &[10], 12, &wet).unwrap_err();
        assert!(why.contains("foundation") && why.contains("64 格"), "{why}");
    }

    #[test]
    fn automatic_origin_avoids_water_along_the_full_bus_footprint() {
        let mut grid = Grid::new(0, 0, 20, 8);
        grid.cells.fill(b'.');
        for row in grid.cells.chunks_exact_mut(20) {
            row[7] = b'~';
        }
        assert_eq!(nearest_site(&grid, (5, 2), (9, 2, 2), &[], 240), Some((8, 2)));
    }

    #[test]
    fn nearest_site_returns_none_for_undersized_or_empty_grids() {
        let mut small_h = Grid::new(0, 0, 20, 3);
        small_h.cells.fill(b'.');
        assert_eq!(nearest_site(&small_h, (5, 2), (9, 2, 2), &[], 240), None);

        let mut small_w = Grid::new(0, 0, 8, 8);
        small_w.cells.fill(b'.');
        assert_eq!(nearest_site(&small_w, (5, 2), (9, 2, 2), &[], 240), None);

        let empty = Grid::new(0, 0, 0, 0);
        assert_eq!(nearest_site(&empty, (0, 0), (0, 0, 0), &[], 240), None);
    }

    #[test]
    fn blasted_site_avoids_dense_cliffs() {
        let mut grid = Grid::new(0, 0, 100, 200);
        grid.cells.fill(b'.');
        for x in (0..100).step_by(4) {
            for y in 0..60 {
                grid.cells[y * 100 + x] = b'X';
            }
        }
        grid.cells[150 * 100 + 50] = b'X';
        let free = |c| is_free_ch(c) || c == b'X';
        let cliffs = cell_sums(&grid, |cell| cell == b'X');
        let near = best_site(&grid, (50, 20), (100, 10, 10), &[], 100, free, None).unwrap();
        let sparse = best_site(&grid, (50, 20), (100, 10, 10), &[], 100, free, Some(&cliffs)).unwrap();
        assert_eq!((near.1, sparse.1), (20, 70), "the cliffs end at y=60");
    }

    #[test]
    fn nearest_site_wide_corridor_skips_narrow_shore_and_overlapping_district() {
        // 700x280 dry map with an eastern lake blocking y=200..280 at x=169..400,
        // and an existing district blocking x=300..500 at y=0..70 -> a wide 560-tile
        // corridor must skip both the narrow shore and the east obstacle.
        let mut grid = Grid::new(0, 0, 700, 280);
        grid.cells.fill(b'.');
        for y in 200..280 {
            for x in 169..400 {
                grid.cells[y * 700 + x] = b'~';
            }
        }
        let existing = [BoxI::new(300, 0, 500, 70)];
        let picked = nearest_site(&grid, (0, 220), (560, 28, 60), &existing, 560)
            .expect("should find clear 560-wide corridor");
        assert!(picked.1 + 60 <= 200, "picked site overlaps eastern lake: {picked:?}");
        assert!(picked.1 - 36 >= 74, "picked site lease overlaps existing district: {picked:?}");

        // Scattered ore tiles ('R') block strict `is_site_free_ch` on wide plains, while
        // `nearest_site_matching(..., is_free_ch)` still finds the 560-wide corridor while
        // rejecting water ('~') and existing buildings ('#').
        let mut ore_grid = grid.clone();
        for x in (100..650).step_by(200) {
            for y in 80..200 {
                ore_grid.cells[y * 700 + x] = b'R';
            }
        }
        assert_eq!(nearest_site(&ore_grid, (0, 220), (560, 28, 60), &existing, 560), None);
        let ore_picked = nearest_site_matching(&ore_grid, (0, 220), (560, 28, 60), &existing, 560, is_free_ch)
            .expect("wide corridor fallback over ore must succeed");
        assert!(ore_picked.1 + 60 <= 200 && ore_picked.1 - 36 >= 74, "{ore_picked:?}");

        // Verify north=36 covers full initial_bus_bounds y0 (y-36) so cliffs inside [y-36..y-32]
        // never slip into add_terrain_step and trigger Vulcanus cliff-explosives on Nauvis.
        let mut cliff_grid = Grid::new(0, 0, 700, 280);
        cliff_grid.cells.fill(b'.');
        for x in 10..600 {
            cliff_grid.cells[100 * 700 + x] = b'X';
        }
        let cliff_picked = nearest_site_matching(&cliff_grid, (0, 134), (640, 36, 60), &[], 640, is_free_ch)
            .expect("should shift clear of cliff line at y=100");
        assert!(cliff_picked.1 - 36 > 100 || cliff_picked.1 + 60 <= 100, "picked site includes cliff in bounds.y0..y1: {cliff_picked:?}");
    }

    #[test]
    fn orbit_rejects_the_old_silo_site_before_placing_modules() {
        let mut grid = Grid::new(-483, -190, -123, -94);
        grid.cells.fill(b'.');
        let main = BoxI::new(-33, -125, 207, -29);
        let pick = |width, obstacles: &[BoxI]| nearest_site_matching(
            &grid, (-483,-154), (360,36,60), obstacles, width, is_free_ch);
        assert_eq!(pick(360, &[main]), Some((-483,-154)));
        let width = projected_width("bus-nauvis-orbit",360);
        assert!(-483 + width - 12 >= 206);
        assert_eq!(pick(width, &[main]), None);
        assert_eq!(pick(width, &[BoxI::new(202,-180,205,-177)]), None);
        assert_eq!(pick(width, &[BoxI::new(230,-180,240,-177)]), None);
        assert_eq!(pick(width, &[BoxI::new(245,-180,255,-177)]), Some((-483,-154)));
    }

    #[test]
    fn vulcanus_auto_origin_prefers_wide_plain_over_narrow_512_pocket() {
        use std::sync::{Arc, RwLock};
        struct VulcanusSiteMockBridge {
            cliff: bool,
        }
        impl crate::core::Bridge for VulcanusSiteMockBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 100})),
                    "set_config" | "export_prototypes" => Ok(json!({})),
                    "read_map_tags" => Ok(json!({"tags": []})),
                    "agent_status" => Ok(json!([])),
                    "scan_area" => {
                        let ((x0, y0), (x1, y1)): ((i64, i64), (i64, i64)) =
                            serde_json::from_value(args["area"].clone())?;
                        let mut rows = Vec::with_capacity((y1 - y0) as usize);
                        for y in y0..y1 {
                            let mut row = String::with_capacity((x1 - x0) as usize);
                            for x in x0..x1 {
                                // Inside the initial 512x512 window (-256..256), only a narrow 140-wide pocket
                                // at x in -60..80, y in -40..40 is dry; outside it, y in -380..-260 and x in -200..200
                                // is a wide 360+ dry plain visible in the 768/1024 window.
                                let in_narrow_pocket = (-60..80).contains(&x) && (-40..40).contains(&y);
                                let in_wide_plain = (-200..200).contains(&x) && (-380..-260).contains(&y);
                                row.push(match in_narrow_pocket || in_wide_plain {
                                    true if self.cliff && in_wide_plain && [-60, 60].contains(&x) => 'X',
                                    true => '.',
                                    false => 'L',
                                });
                            }
                            rows.push(row);
                        }
                        Ok(json!({"x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows}))
                    }
                    other => Err(Error::Command(format!("unexpected vulcanus site mock call: {other}"))),
                }
            }
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-vulc-origin-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Arc::new(RwLock::new(crate::core::Settings {
            surface: "vulcanus".into(),
            state_file: dir.join("world_state.json"),
            ..Default::default()
        }));
        let store = WorldStore::new(&dir, "vulcanus");
        let context = |cliff, tech| {
            let perception = Arc::new(crate::perception::PerceptionEngine::new(
                settings.clone(),
                Arc::new(VulcanusSiteMockBridge { cliff }),
                Some(crate::rules::gamedata::bundled_space_age()),
                Some(tech),
            ));
            LogisticsContext::new(settings.clone(), perception, Some(store.clone()), None, None)
        };
        let ctx = context(false, crate::rules::TechState::everything());
        let picked = auto_origin(&ctx, crate::execution::district::store(&ctx).unwrap(), "vulcanus", "bus-vulcanus-bootstrap", None, None).unwrap();
        assert!(
            picked.1 <= -260 && picked.1 >= -380,
            "vulcanus must prefer the 360-wide plain over the 140-wide pocket in the 512 window: got {picked:?}"
        );
        let sized = |width| auto_origin(
            &ctx, crate::execution::district::store(&ctx).unwrap(), "vulcanus", "bus-vulcanus-bootstrap", Some(width), None,
        );
        assert!(picked.0 + 390 > 200, "the default site leaves less than 390 tiles: got {picked:?}");
        let wide = sized(390).unwrap();
        assert!((-380..-260).contains(&wide.1) && wide.0 >= -200 && wide.0 + 390 <= 200,
            "all 390 tiles must lie in the plain: got {wide:?}");
        let error = sized(500).unwrap_err().to_string();
        assert!(error.contains("500"), "{error}");

        let deep = |ctx: &LogisticsContext, depth| auto_origin(
            ctx, crate::execution::district::store(ctx).unwrap(), "vulcanus", "bus-vulcanus-bootstrap", Some(390), Some(depth),
        );
        let (_, y) = deep(&ctx, 80).unwrap();
        assert!(y - 20 >= -380 && y + 80 <= -260, "80 tiles south of the bus must lie in the plain: got {y}");
        let error = deep(&ctx, 115).unwrap_err().to_string();
        assert!(error.contains("115"), "{error}");

        let blast = context(true, crate::rules::TechState::everything());
        let (x, y) = deep(&blast, 40).unwrap();
        assert!((-380..-260).contains(&y) && x >= -200 && x + 390 <= 200, "a cliff can be blown up: got {:?}", (x, y));
        assert!(deep(&context(true, crate::rules::TechState::default()), 40).is_err(), "no explosives yet");
        // No clear strip between the cliffs is wide enough, whether or not a width is given.
        let (_, y) = auto_origin(&blast, crate::execution::district::store(&blast).unwrap(), "vulcanus", "bus-vulcanus-bootstrap", None, Some(40)).unwrap();
        assert!(y - 20 >= -380 && y + 40 <= -260, "a depth alone may also use cliffs: got {y}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nauvis_bus_main_prefers_nearby_starter_power_corridor_over_distant_640_plain() {
        use std::sync::{Arc, RwLock};
        struct NauvisStarterMockBridge;
        impl crate::core::Bridge for NauvisStarterMockBridge {
            fn call(&self, cmd: &str, args: Json) -> Result<Json> {
                match cmd {
                    "ping" => Ok(json!({"ok": true, "tick": 100})),
                    "set_config" | "export_prototypes" => Ok(json!({})),
                    "read_map_tags" => Ok(json!({"tags": []})),
                    "agent_status" => Ok(json!([])),
                    "scan_area" => {
                        let ((x0, y0), (x1, y1)): ((i64, i64), (i64, i64)) =
                            serde_json::from_value(args["area"].clone())?;
                        let mut rows = Vec::with_capacity((y1 - y0) as usize);
                        for y in y0..y1 {
                            let mut row = String::with_capacity((x1 - x0) as usize);
                            for x in x0..x1 {
                                // Near starter power (45, 3): clean 200-wide corridor at x in -40..170, y in -40..70.
                                // Far away: clean 640-wide plain at x in -450..220, y in -420..-310.
                                let near_corridor = (-40..170).contains(&x) && (-40..70).contains(&y);
                                let far_plain = (-450..220).contains(&x) && (-420..-310).contains(&y);
                                row.push(if near_corridor || far_plain { '.' } else { '~' });
                            }
                            rows.push(row);
                        }
                        Ok(json!({"x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0, "rows": rows}))
                    }
                    other => Err(Error::Command(format!("unexpected nauvis site mock call: {other}"))),
                }
            }
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-nauvis-origin-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, "nauvis");
        let mut seed_tx = WorldTransaction::new("seed-bootstrap");
        seed_tx.district_data_updates.insert("bootstrap".into(), json!({"power_center": [45.0, 3.0]}));
        store.commit_tx(&seed_tx, Some("nauvis")).unwrap();
        let settings = Arc::new(RwLock::new(crate::core::Settings {
            surface: "nauvis".into(),
            state_file: dir.join("world_state.json"),
            ..Default::default()
        }));
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            Arc::new(NauvisStarterMockBridge),
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(crate::rules::TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, Some(store), None, None);
        let picked = auto_origin(&ctx, crate::execution::district::store(&ctx).unwrap(), "nauvis", "bus-main", None, None).unwrap();
        assert!(
            picked.0 >= -40 && picked.1 >= -40 && picked.1 <= 70,
            "bus-main must stay near starter power instead of jumping 380 tiles away: got {picked:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
