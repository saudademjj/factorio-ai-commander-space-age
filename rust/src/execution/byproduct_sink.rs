//! Vulcanus byproduct overflow sinks and locked-line repair.
//!
//! `molten-copper-from-lava` / `molten-iron-from-lava` produce stone as a solid byproduct.
//! A finite steel-chest buffer eventually fills; the belt backs up, the foundry enters
//! `full_output`, and every casting machine downstream starves. The last way out is a belt
//! from the buffer tail to a nearby lava shore plus an inserter dropping surplus stone into
//! lava (Space Age tile `lava` / `lava-hot` sets `destroys_dropped_items = true`, checked in
//! `data/space-age/prototypes/tile/tiles-vulcanus.lua`). Recyclers are not craftable on
//! Vulcanus: their recipe requires `magnetic-field >= 99` and Vulcanus has 25.
//!
//! Normal consumers (stone bricks, concrete) keep taking from the bus lane first; only the
//! surplus routed to the `byproduct_buffer` tail is destroyed. No map coordinates are
//! hardcoded: the buffer tail, terrain and target shore all come from the ledger and scan.

use super::{district, plan_run};
use crate::core::{BuildMode, Error, Json, JsonExt, Result};
use crate::geometry::bus_layout::BusState;
use crate::geometry::templates::base::{Entity, E, N, S, W};
use crate::logistics::LogisticsContext;
use crate::world::{Plan, PlanStep};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

fn short_hash(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    let hex = format!("{:x}", h.finalize());
    hex[..12].to_string()
}

pub(crate) fn ensure_vulcanus_stone_lava_sink(
    ctx: &LogisticsContext,
    src: &str,
    district_id: &str,
    bus: &BusState,
    mode: BuildMode,
) -> Result<(usize, Vec<String>)> {
    ensure_vulcanus_buffer_lava_sinks(ctx, src, district_id, bus, mode, Some("stone"), None)
}

pub(crate) fn ensure_vulcanus_byproduct_lava_sink(
    ctx: &LogisticsContext,
    src: &str,
    district_id: &str,
    bus: &BusState,
    mode: BuildMode,
    item: &str,
    module_id: &str,
) -> Result<(usize, Vec<String>)> {
    ensure_vulcanus_buffer_lava_sinks(
        ctx,
        src,
        district_id,
        bus,
        mode,
        Some(item),
        Some(module_id),
    )
}

fn ensure_vulcanus_buffer_lava_sinks(
    ctx: &LogisticsContext,
    src: &str,
    district_id: &str,
    bus: &BusState,
    mode: BuildMode,
    item_filter: Option<&str>,
    module_filter: Option<&str>,
) -> Result<(usize, Vec<String>)> {
    if mode == BuildMode::Ghost || crate::rules::surface_ctx::canonical_planet(src) != "vulcanus" {
        return Ok((0, vec![]));
    }
    let data = ctx.data();
    let belt_name = bus.belt_now();
    let sink_inserter = ctx.tech().best("inserter", &data, None);
    // Prefer medium-electric-pole on Vulcanus (wood-free: iron/copper/steel only) when unlocked.
    let pole_name = if data.poles.contains_key("medium-electric-pole")
        && ctx.tech().entity_enabled("medium-electric-pole", &data)
    {
        "medium-electric-pole".to_string()
    } else if data.poles.contains_key(&bus.pole) {
        bus.pole.clone()
    } else {
        "small-electric-pole".to_string()
    };
    let Some(pole_proto) = data.poles.get(&pole_name).cloned() else {
        return Ok((0, vec![]));
    };

    let store = district::store(ctx)?;
    let (mut asset_tiles, mut existing_poles) = store.with_snapshot(Some(src), |snap| {
        let mut tiles: HashSet<(i64, i64)> = HashSet::new();
        let mut poles: Vec<(i64, i64)> = Vec::new();
        for a in snap.assets.assets.values() {
            if a.owner != "ai" {
                continue;
            }
            for dx in 0..a.w.max(1) {
                for dy in 0..a.h.max(1) {
                    tiles.insert((a.x + dx, a.y + dy));
                }
            }
            if data.poles.contains_key(&a.name) {
                poles.push((a.x, a.y));
            }
        }
        (tiles, poles)
    })?;

    let banned = ctx.zones()?.1;
    let mut occupied_bus_tiles: HashSet<(i64, i64)> = HashSet::new();
    for m in bus.modules.iter().chain(&bus.detached) {
        for e in &m.entities {
            occupied_bus_tiles.extend(e.tiles());
            if data.poles.contains_key(&e.name) {
                existing_poles.push((e.x, e.y));
            }
        }
    }
    for e in &bus.poles {
        occupied_bus_tiles.extend(e.tiles());
        if data.poles.contains_key(&e.name) {
            existing_poles.push((e.x, e.y));
        }
    }

    let supplier = crate::logistics::mining::Supplier::new(ctx.clone())?;
    let mut retrofitted = 0usize;
    let mut warnings = Vec::new();

    for m in bus.modules.iter().chain(&bus.detached).filter(|m| {
        m.kind == "byproduct_buffer"
            && module_filter.is_none_or(|id| m.id == id)
            && m.ports.iter().any(|p| {
                p.kind == "in"
                    && p.items
                        .iter()
                        .any(|it| item_filter.is_none_or(|want| want == it))
            })
    }) {
        let mod_belts: HashSet<(i64, i64)> = m
            .entities
            .iter()
            .filter(|e| data.belts.contains_key(&e.name))
            .map(|e| (e.x, e.y))
            .collect();
        let Some((start, start_dir)) = m
            .entities
            .iter()
            .filter(|e| data.belts.contains_key(&e.name))
            .find_map(|e| {
                let next = crate::geometry::templates::base::add((e.x, e.y), e.d, 1);
                (!mod_belts.contains(&next)).then_some((next, e.d))
            })
        else {
            continue;
        };

        let plan_id = format!(
            "vulcanus-stone-lava-sink-{src}-{}",
            short_hash(&[src, district_id, &m.id])
        );
        let mut recorded =
            store.with_snapshot(Some(src), |s| s.plans.get(&plan_id).cloned())?;
        if recorded.as_ref().is_some_and(|r| {
            r.status == "done"
                || (!r.plan.steps.is_empty() && r.plan.steps.iter().all(|s| s.status == "done"))
        }) {
            continue;
        }
        if occupied_bus_tiles.contains(&start) || asset_tiles.contains(&start) {
            continue;
        }

        if recorded.as_ref().is_none_or(|r| r.status == "abandoned") {
            let radius = 140i64;
            let gx0 = start.0 - radius;
            let gy0 = start.1 - radius;
            let gx1 = start.0 + radius;
            let gy1 = start.1 + radius;
            let g = ctx.scan_grid(gx0, gy0, gx1, gy1)?;
            let is_free_dry = |t: (i64, i64)| {
                g.at(t) == b'.'
                    && !occupied_bus_tiles.contains(&t)
                    && !asset_tiles.contains(&t)
                    && !crate::logistics::base::is_tile_in_boxes(t, &banned)
            };

            // Collect dry shore tiles adjacent to lava ('L') with a dry belt tile directly behind.
            let mut raw_shores: Vec<(i64, (i64, i64), i64)> = Vec::new();
            for y in (gy0 + 2)..(gy1 - 2) {
                for x in (gx0 + 2)..(gx1 - 2) {
                    if !is_free_dry((x, y)) {
                        continue;
                    }
                    for lava_dir in [N, E, S, W] {
                        let lava_tile = crate::geometry::templates::base::add((x, y), lava_dir, 1);
                        let belt_tile = crate::geometry::templates::base::add(
                            (x, y),
                            crate::geometry::templates::base::opposite(lava_dir),
                            1,
                        );
                        if g.at(lava_tile) == b'L' && is_free_dry(belt_tile) {
                            let d = (x - start.0).abs() + (y - start.1).abs();
                            raw_shores.push((d, (x, y), lava_dir));
                            break;
                        }
                    }
                }
            }
            raw_shores.sort_by_key(|r| (r.0, r.1 .0, r.1 .1));
            let mut shore_cands: Vec<((i64, i64), i64)> = Vec::new();
            for (_, pos, ldir) in raw_shores {
                if shore_cands
                    .iter()
                    .all(|(p, _)| (p.0 - pos.0).abs() + (p.1 - pos.1).abs() >= 6)
                {
                    shore_cands.push((pos, ldir));
                    if shore_cands.len() >= 12 {
                        break;
                    }
                }
            }

            // Relax a corridor out of the bus keepout reserve in the tail's direction.
            // Detached north-fallback buffers sit inside the north lane reserve, so the
            // first 5 tiles are not enough to reach open terrain.
            // Allow the route to leave the bus keepout reserve in the tail's direction.
            // Detached north-fallback buffers sit inside the north lane reserve, so the
            // normal keepout would otherwise trap the sink belt at the buffer tail.
            let (side_a, side_b) = if start_dir == N || start_dir == S {
                (E, W)
            } else {
                (N, S)
            };
            let mut allowed: HashSet<(i64, i64)> = HashSet::new();
            for step in 0..=32 {
                let c = crate::geometry::templates::base::add(start, start_dir, step);
                for off in 0..=3 {
                    for t in [
                        crate::geometry::templates::base::add(c, side_a, off),
                        crate::geometry::templates::base::add(c, side_b, off),
                    ] {
                        if !occupied_bus_tiles.contains(&t)
                            && !asset_tiles.contains(&t)
                            && !crate::logistics::base::is_tile_in_boxes(t, &banned)
                        {
                            allowed.insert(t);
                        }
                    }
                }
            }
            let pw = pole_proto.size.0.max(1);
            let ph = pole_proto.size.1.max(1);
            let pole_covers = |p: (i64, i64), t: (i64, i64)| {
                let cx = p.0 as f64 + pw as f64 / 2.0;
                let cy = p.1 as f64 + ph as f64 / 2.0;
                ((t.0 as f64 + 0.5) - cx).abs() <= pole_proto.supply_distance + 1e-6
                    && ((t.1 as f64 + 0.5) - cy).abs() <= pole_proto.supply_distance + 1e-6
            };

            let mut chosen: Option<Vec<Entity>> = None;
            let mut already_live = false;
            let mut last_block = format!("shores={}", shore_cands.len());
            'shore: for (shore_pos, lava_dir) in shore_cands {
                let ins_dir = crate::geometry::templates::base::opposite(lava_dir);
                let belt1 = crate::geometry::templates::base::add(shore_pos, ins_dir, 1);
                let perp_dirs = if lava_dir == N || lava_dir == S { [E, W] } else { [S, N] };
                let second_pair = perp_dirs.into_iter().find_map(|tdir| {
                    let s2 = crate::geometry::templates::base::add(shore_pos, tdir, 1);
                    let l2 = crate::geometry::templates::base::add(s2, lava_dir, 1);
                    let b2 = crate::geometry::templates::base::add(s2, ins_dir, 1);
                    (is_free_dry(s2) && g.at(l2) == b'L' && is_free_dry(b2))
                        .then_some((s2, b2, tdir))
                });
                let (goal_dir, extra_tail) = match second_pair {
                    Some((s2, b2, tdir)) => (tdir, Some((s2, b2, tdir))),
                    None => (lava_dir, None),
                };

                let mut av: crate::geometry::routers::belt_router::FxSet<(i64, i64)> = Default::default();
                av.insert(shore_pos);
                if let Some((s2, b2, _)) = extra_tail {
                    av.insert(s2);
                    av.insert(b2);
                }
                let belt_path = match supplier
                    .route(
                        &belt_name,
                        start,
                        start_dir,
                        belt1,
                        goal_dir,
                        &[],
                        &av,
                        false,
                        true,
                        None,
                        true,
                        Some(&allowed),
                        None,
                    )
                    .or_else(|_| {
                        supplier.route(
                            &belt_name,
                            start,
                            start_dir,
                            belt1,
                            goal_dir,
                            &[],
                            &av,
                            true,
                            false,
                            None,
                            true,
                            Some(&allowed),
                            None,
                        )
                    }) {
                    Ok(path) => path,
                    Err(err) => {
                        last_block = format!("route {:?}->{:?} d={goal_dir}: {err}", start, belt1);
                        continue;
                    }
                };

                let mut cand: Vec<Entity> = belt_path.clone();
                let mut ins_tiles = vec![shore_pos];
                cand.push(Entity::new(&sink_inserter, shore_pos.0, shore_pos.1, 1, 1, ins_dir).role("lava-sink"));
                if let Some((s2, b2, tdir)) = extra_tail {
                    cand.push(Entity::new(&belt_name, b2.0, b2.1, 1, 1, tdir).role("lava-sink"));
                    cand.push(Entity::new(&sink_inserter, s2.0, s2.1, 1, 1, ins_dir).role("lava-sink"));
                    ins_tiles.push(s2);
                }
                let mut taken: crate::geometry::routers::belt_router::FxSet<(i64, i64)> = Default::default();
                for e in &cand {
                    for t in e.tiles() {
                        taken.insert(t);
                    }
                }
                taken.extend(occupied_bus_tiles.iter().copied());
                taken.extend(asset_tiles.iter().copied());

                // Place a pole covering the lava-shore inserter(s) and chain poles back to the bus grid.
                let mut pole_cands: Vec<(i64, (i64, i64))> = Vec::new();
                for dy in -3..=3 {
                    for dx in -3..=3 {
                        let p = (shore_pos.0 + dx, shore_pos.1 + dy);
                        let mut ok_box = true;
                        for oy in 0..ph {
                            for ox in 0..pw {
                                let t = (p.0 + ox, p.1 + oy);
                                if !is_free_dry(t) || taken.contains(&t) {
                                    ok_box = false;
                                }
                            }
                        }
                        if ok_box && ins_tiles.iter().all(|&it| pole_covers(p, it)) {
                            pole_cands.push((dx.abs() + dy.abs(), p));
                        }
                    }
                }
                pole_cands.sort_by_key(|r| (r.0, r.1 .0, r.1 .1));
                let Some((_, shore_pole_pos)) = pole_cands.first().copied() else {
                    last_block = format!("pole at shore {:?}", shore_pos);
                    continue;
                };
                let shore_pole = Entity::new(&pole_name, shore_pole_pos.0, shore_pole_pos.1, pw, ph, N).role("power");
                taken.extend(shore_pole.tiles());
                // Reverse belt_path so tiles[0] is at the lava shore matching start_poles = [shore_pole_pos],
                // and filter anchor poles to a local +/-48 bbox around the belt so poles_along never
                // expands scan_grid across distant unrelated districts.
                let mut rev_path = belt_path.clone();
                rev_path.reverse();
                let bmin_x = belt_path.iter().map(|e| e.x).min().unwrap_or(start.0) - 48;
                let bmax_x = belt_path.iter().map(|e| e.x).max().unwrap_or(start.0) + 48;
                let bmin_y = belt_path.iter().map(|e| e.y).min().unwrap_or(start.1) - 48;
                let bmax_y = belt_path.iter().map(|e| e.y).max().unwrap_or(start.1) + 48;
                let mut near_poles: Vec<(i64, i64)> = existing_poles
                    .iter()
                    .copied()
                    .filter(|&(px, py)| px >= bmin_x && px <= bmax_x && py >= bmin_y && py <= bmax_y)
                    .collect();
                if near_poles.is_empty() && !existing_poles.is_empty() {
                    let mut by_dist = existing_poles.clone();
                    by_dist.sort_by_key(|&(px, py)| (px - start.0).abs() + (py - start.1).abs());
                    by_dist.truncate(8);
                    near_poles = by_dist;
                }
                let line_poles = match supplier.poles_along_with_allowed(
                    &rev_path,
                    &[shore_pole_pos],
                    &near_poles,
                    &pole_name,
                    &taken,
                    6,
                    Some(&allowed),
                ) {
                    Ok(poles) => poles,
                    Err(err) => {
                        last_block = format!("poles: {err}");
                        continue;
                    }
                };
                cand.push(shore_pole);
                cand.extend(line_poles);

                let check = ctx.bridge().call(
                    "check_placement",
                    json!({
                        "surface": src,
                        "mode": mode.as_str(),
                        "entities": ctx.to_specs(&cand),
                    }),
                )?;
                let conflict = check["preflight"]["conflict"].as_u64().unwrap_or(0);
                let pblock = check["preflight"]["player_block"].as_u64().unwrap_or(0);
                let exists = check["preflight"]["exists"].as_u64().unwrap_or(0);
                if conflict == 0 && pblock == 0 {
                    if exists as usize == cand.len() {
                        already_live = true;
                    } else {
                        chosen = Some(cand);
                    }
                    break 'shore;
                }
            }

            if already_live {
                continue;
            }
            let Some(entities) = chosen else {
                warnings.push(format!(
                    "{src} 模块 {} 石头岩浆排渣受阻（140 格内无可达熔岩岸线或供电受阻：{last_block}）",
                    m.id
                ));
                continue;
            };
            let mut plan = Plan::new(&plan_id, &format!("vulcanus-stone-lava-sink:{src}"), 0.0);
            plan.district_id = district_id.to_string();
            let mut step = PlanStep::new(
                "lava_sink",
                "standalone",
                &format!("为 {src} 模块 {} 铺设石头岩浆排渣带", m.id),
            );
            step.params
                .insert("entities".into(), serde_json::to_value(&entities)?);
            step.params.insert("_skip_follow_up".into(), json!(true));
            plan.steps.push(step);
            let snap = store.save_plan(&plan, Some(src), "pending")?;
            recorded = snap.plans.get(&plan_id).cloned();
        }

        let Some(rec) = recorded else {
            continue;
        };
        let placed_entities: Vec<Entity> = rec
            .plan
            .steps
            .first()
            .and_then(|s| s.params.get("entities"))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        match plan_run::run_locked(
            ctx,
            rec.clone(),
            plan_run::Options {
                mode: Some(mode),
                max_steps: 1,
                wait: true,
                timeout: 120.0,
            },
        ) {
            Ok(progress) if progress.list_of("left").is_empty() => {
                for e in &placed_entities {
                    occupied_bus_tiles.extend(e.tiles());
                    asset_tiles.extend(e.tiles());
                    if data.poles.contains_key(&e.name) {
                        existing_poles.push((e.x, e.y));
                    }
                }
                retrofitted += 1;
            }
            Ok(progress) => {
                let _ = store.save_plan(&rec.plan, Some(src), "abandoned");
                warnings.push(format!(
                    "{src} 模块 {} 石头岩浆排渣补装未完成（{plan_id}）：{progress}",
                    m.id
                ));
            }
            Err(err) => {
                let _ = store.save_plan(&rec.plan, Some(src), "abandoned");
                warnings.push(format!(
                    "{src} 模块 {} 石头岩浆排渣补装失败（{plan_id}）：{err}",
                    m.id
                ));
            }
        }
    }
    Ok((retrofitted, warnings))
}


fn is_item_buffer(module: &crate::geometry::bus_layout::ModuleRec, item: &str) -> bool {
    module.kind == "byproduct_buffer"
        && module
            .ports
            .iter()
            .any(|p| p.kind == "in" && p.items.iter().any(|it| it == item))
}

fn find_machine_module<'a>(
    bus: &'a BusState,
    row: &Json,
) -> Option<&'a crate::geometry::bus_layout::ModuleRec> {
    let x = row["x"].as_f64()?;
    let y = row["y"].as_f64()?;
    let name = row["name"].as_str()?;
    let recipe = row["recipe"].as_str();
    bus.modules.iter().chain(&bus.detached).find(|m| {
        m.entities.iter().any(|e| {
            if e.name != name {
                return false;
            }
            if let Some(recipe) = recipe {
                if e.recipe.as_deref() != Some(recipe) {
                    return false;
                }
            }
            let cx = e.x as f64 + e.w as f64 / 2.0;
            let cy = e.y as f64 + e.h as f64 / 2.0;
            (cx - x).abs() <= 1.0 && (cy - y).abs() <= 1.0
        })
    })
}

fn bus_scan_area(bus: &BusState) -> (i64, i64, i64, i64) {
    let mut x0 = i64::MAX;
    let mut y0 = i64::MAX;
    let mut x1 = i64::MIN;
    let mut y1 = i64::MIN;
    let mut include = |x: i64, y: i64, w: i64, h: i64| {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x + w.max(1));
        y1 = y1.max(y + h.max(1));
    };
    include(bus.x0, bus.b, 1, 1);
    include(bus.end_x, bus.b, 1, 1);
    for m in bus.modules.iter().chain(&bus.detached) {
        include(m.x, m.y, m.width, m.height);
        for e in &m.entities {
            include(e.x, e.y, e.w, e.h);
        }
        for p in &m.ports {
            include(p.x, p.y, 1, 1);
        }
    }
    for e in &bus.poles {
        include(e.x, e.y, e.w, e.h);
    }
    for t in &bus.taps {
        include(t.x, bus.b, 2, 1);
    }
    for f in &bus.feeds {
        include(f.c, bus.b, 2, 1);
    }
    for c in &bus.crossings {
        include(c.col, c.top.1, 1, 1);
        include(c.col, c.exit.1, 1, 1);
    }
    if x0 > x1 || y0 > y1 {
        return (bus.x0 - 64, bus.b - 64, bus.x0 + 64, bus.b + 64);
    }
    (x0 - 8, y0 - 8, x1 + 8, y1 + 8)
}

/// Detect locked Vulcanus byproduct lines from the live game and give them a lava overflow
/// sink. A producer is locked when it is `full_output`, its recipe has both an item and a
/// fluid product, its item output holds the byproduct while the fluid product side is empty,
/// and a consumer of that fluid is starving in the same district. Healthy lines build nothing.
pub(crate) fn repair_locked_byproducts(
    ctx: &LogisticsContext,
    district_id: &str,
    mode: &str,
) -> Result<Json> {
    let src = ctx.surface();
    if crate::rules::surface_ctx::canonical_planet(&src) != "vulcanus" {
        return Ok(json!({"surface":src,"district":district_id,"skipped":"not_vulcanus"}));
    }
    let build_mode = BuildMode::parse(mode).unwrap_or(BuildMode::Instant);
    if build_mode == BuildMode::Ghost {
        return Ok(json!({"surface":src,"district":district_id,"skipped":"ghost_mode"}));
    }
    let store = district::store(ctx)?;
    let (bounds, bus_val) = store.with_snapshot(Some(&src), |snap| {
        let bounds = snap.spatial.districts.get(district_id).map(|d| {
            let b = &d.bounds;
            (b.x0, b.y0, b.x1, b.y1)
        });
        let bus = snap
            .district_data
            .get(district_id)
            .and_then(|b| b.get("bus_state"))
            .cloned();
        (bounds, bus)
    })?;
    let Some(bus_val) = bus_val else {
        return Ok(json!({"surface":src,"district":district_id,"skipped":"no_bus_state"}));
    };
    let bus: BusState = serde_json::from_value(bus_val)
        .map_err(|e| Error::Command(format!("领地 {district_id} 总线账本无法解析：{e}")))?;
    let area = bounds.unwrap_or_else(|| bus_scan_area(&bus));
    let scan = ctx.bridge().call(
        "byproduct_scan",
        json!({
            "surface": src,
            "area": [[area.0, area.1], [area.2, area.3]],
        }),
    )?;
    let rows = scan["machines"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let data = ctx.data();
    let mut locked = Vec::new();
    let mut targets: Vec<(String, String)> = Vec::new();
    let mut warnings = Vec::new();

    for row in &rows {
        let status = row["status"].as_str().unwrap_or("");
        if !matches!(status, "full_output" | "not_enough_space_in_output") {
            continue;
        }
        let Some(recipe_name) = row["recipe"].as_str() else {
            continue;
        };
        let Some(recipe) = data.recipes.get(recipe_name) else {
            continue;
        };
        let item_products: Vec<&str> = recipe
            .products
            .iter()
            .filter(|p| p.kind == "item")
            .map(|p| p.name.as_str())
            .collect();
        let fluid_products: Vec<&str> = recipe
            .products
            .iter()
            .filter(|p| p.kind == "fluid")
            .map(|p| p.name.as_str())
            .collect();
        if item_products.is_empty() || fluid_products.is_empty() {
            continue;
        }
        let out_map = row.get("output").and_then(|v| v.as_object());
        let fluid_map = row.get("fluids").and_then(|v| v.as_object());
        let Some(byproduct) = item_products.iter().copied().find(|name| {
            out_map
                .and_then(|m| m.get(*name))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                >= 1.0
        }) else {
            continue;
        };
        let fluid_empty = fluid_products.iter().all(|name| {
            fluid_map
                .and_then(|m| m.get(*name))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                <= 1e-6
        });
        if !fluid_empty {
            continue;
        }
        let starving: Vec<&Json> = rows
            .iter()
            .filter(|r| {
                let st = r["status"].as_str().unwrap_or("");
                if !matches!(
                    st,
                    "fluid_ingredient_shortage"
                        | "item_ingredient_shortage"
                        | "no_ingredients"
                ) {
                    return false;
                }
                let Some(rn) = r["recipe"].as_str() else {
                    return false;
                };
                let Some(rec) = data.recipes.get(rn) else {
                    return false;
                };
                rec.ingredients.iter().any(|ing| {
                    ing.kind == "fluid" && fluid_products.iter().any(|f| *f == ing.name)
                })
            })
            .collect();
        if starving.is_empty() {
            continue;
        }
        let Some(module) = find_machine_module(&bus, row) else {
            warnings.push(format!(
                "{} {} 无对应账本模块",
                row["name"].as_str().unwrap_or(""),
                recipe_name
            ));
            continue;
        };
        let lanes: HashSet<i64> = bus
            .feeds
            .iter()
            .filter(|f| f.module == module.id)
            .filter_map(|f| {
                bus.lanes
                    .iter()
                    .find(|ln| ln.index == f.lane && ln.item == byproduct)
                    .map(|ln| ln.index)
            })
            .collect();
        let mut buffers: Vec<String> = bus
            .taps
            .iter()
            .filter(|t| {
                lanes.contains(&t.lane)
                    && bus
                        .modules
                        .iter()
                        .chain(&bus.detached)
                        .any(|m| m.id == t.module && is_item_buffer(m, byproduct))
            })
            .map(|t| t.module.clone())
            .collect();
        if buffers.is_empty() {
            buffers = bus
                .modules
                .iter()
                .chain(&bus.detached)
                .filter(|m| is_item_buffer(m, byproduct))
                .map(|m| m.id.clone())
                .collect();
        }
        buffers.sort();
        buffers.dedup();
        if buffers.is_empty() {
            warnings.push(format!(
                "{} {} 副产物 {} 没有 byproduct_buffer 排放线",
                module.id, recipe_name, byproduct
            ));
        }
        for b in &buffers {
            if !targets
                .iter()
                .any(|(item, mid)| item == byproduct && mid == b)
            {
                targets.push((byproduct.to_string(), b.clone()));
            }
        }
        locked.push(json!({
            "module": module.id,
            "machine": row["name"],
            "x": row["x"],
            "y": row["y"],
            "recipe": recipe_name,
            "byproduct": byproduct,
            "blocked_fluid": fluid_products,
            "item_output": out_map.and_then(|m| m.get(byproduct)).cloned().unwrap_or(json!(0)),
            "starving_consumers": starving.iter().map(|r| json!({
                "recipe": r["recipe"],
                "status": r["status"],
                "x": r["x"],
                "y": r["y"],
            })).collect::<Vec<_>>(),
            "buffers": buffers,
        }));
    }

    if locked.is_empty() {
        return Ok(json!({
            "surface": src,
            "district": district_id,
            "locked": [],
            "repaired": [],
            "warnings": warnings,
            "scan_machines": rows.len(),
        }));
    }
    let mut repaired = Vec::new();
    for (item, module_id) in &targets {
        let (added, warns) = ensure_vulcanus_byproduct_lava_sink(
            ctx,
            &src,
            district_id,
            &bus,
            build_mode,
            item,
            module_id,
        )?;
        warnings.extend(warns);
        if added > 0 {
            repaired.push(json!({
                "item": item,
                "module": module_id,
                "added": added,
            }));
        }
    }
    Ok(json!({
        "surface": src,
        "district": district_id,
        "locked": locked,
        "repaired": repaired,
        "warnings": warnings,
        "scan_machines": rows.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::super::mining::check_scoped;
    use crate::core::{Bridge, Error, Json, Result, Settings};
    use crate::logistics::LogisticsContext;
    use crate::perception::PerceptionEngine;
    use crate::rules::TechState;
    use crate::world::WorldStore;
    use serde_json::json;
    use std::sync::{Arc, Mutex, RwLock};

    const FIXTURE: &str = include_str!("../../tests/fixtures/vulcanus-stone-locked.json");

    struct StoneLockBridge {
        locked: bool,
        built: Mutex<Vec<Vec<Json>>>,
        jobs: Mutex<Vec<Json>>,
    }

    impl Bridge for StoneLockBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 1})),
                "read_map_tags" => Ok(json!({"zones": [], "no_ai": []})),
                "job_status" => {
                    let jobs = self.jobs.lock().unwrap();
                    if let Some(id) = args["id"].as_u64() {
                        Ok(jobs
                            .iter()
                            .find(|j| j["id"].as_u64() == Some(id))
                            .cloned()
                            .unwrap_or_else(|| json!({"id": id, "state": "gone"})))
                    } else {
                        Ok(json!(jobs.clone()))
                    }
                }
                "resource_grid" => Ok(json!({"rows": []})),
                "resource_entities" => Ok(json!({"entities": []})),
                "export_prototypes" => match args["kind"].as_str() {
                    Some("recipes") => Ok(json!({
                        "fast-transport-belt": {"e": true},
                        "fast-underground-belt": {"e": true},
                        "fast-inserter": {"e": true},
                        "medium-electric-pole": {"e": true},
                        "small-electric-pole": {"e": true},
                        "molten-copper-from-lava": {"t":16.0,"i":[["item","calcite",1.0],["fluid","lava",500.0]],"p":[["item","stone",15.0],["fluid","molten-copper",250.0]],"c":["metallurgy"],"e":true},
                        "molten-iron-from-lava": {"t":16.0,"i":[["item","calcite",1.0],["fluid","lava",500.0]],"p":[["item","stone",10.0],["fluid","molten-iron",250.0]],"c":["metallurgy"],"e":true},
                        "casting-copper-cable": {"t":1.0,"i":[["fluid","molten-copper",5.0]],"p":[["item","copper-cable",2.0]],"c":["metallurgy"],"e":true},
                        "casting-iron": {"t":3.2,"i":[["fluid","molten-iron",20.0]],"p":[["item","iron-plate",2.0]],"c":["metallurgy"],"e":true},
                        "casting-low-density-structure": {"t":15.0,"i":[["item","plastic-bar",5.0],["fluid","molten-iron",80.0],["fluid","molten-copper",250.0]],"p":[["item","low-density-structure",1.0]],"c":["metallurgy"],"e":true},
                        "casting-iron-gear-wheel": {"t":1.0,"i":[["fluid","molten-iron",10.0]],"p":[["item","iron-gear-wheel",1.0]],"c":["metallurgy"],"e":true},
                        "casting-pipe": {"t":1.0,"i":[["fluid","molten-iron",10.0]],"p":[["item","pipe",1.0]],"c":["metallurgy"],"e":true},
                        "casting-steel": {"t":3.2,"i":[["fluid","molten-iron",30.0]],"p":[["item","steel-plate",1.0]],"c":["metallurgy"],"e":true},
                    })),
                    Some("technologies") => Ok(json!({
                        "electric-energy-distribution-1": {"r": true},
                    })),
                    _ => Ok(json!({})),
                },
                "set_config" => Ok(json!({"ok": true})),
                "get_config" => Ok(json!({
                    "human_margin": 2,
                    "build_mode": "instant",
                    "build_mode_from_game": true,
                    "free_materials": false,
                    "auto_craft": false
                })),
                "generate_chunks" => Ok(json!({"ok": true, "requested": 0})),
                "pole_networks" => Ok(json!({"networks": []})),
                "byproduct_scan" => {
                    let area = args["area"].as_array().unwrap();
                    let x0 = area[0][0].as_i64().unwrap();
                    let x1 = area[1][0].as_i64().unwrap();
                    let launch = x1 > 0;
                    let rows = if !self.locked {
                        if launch {
                            json!([
                                {"name":"foundry","type":"assembling-machine","x":441.5,"y":457.5,"recipe":"molten-copper-from-lava","status":"working","output":{"stone":4},"fluids":{"lava":2000.0,"molten-copper":120.0}},
                                {"name":"foundry","type":"assembling-machine","x":452.5,"y":455.5,"recipe":"casting-copper-cable","status":"working","output":{"copper-cable":12},"fluids":{"molten-copper":50.0}}
                            ])
                        } else {
                            json!([
                                {"name":"foundry","type":"assembling-machine","x":-391.5,"y":403.5,"recipe":"molten-copper-from-lava","status":"working","output":{"stone":3},"fluids":{"lava":2000.0,"molten-copper":80.0}},
                                {"name":"foundry","type":"assembling-machine","x":-380.5,"y":401.5,"recipe":"casting-copper-cable","status":"working","output":{"copper-cable":8},"fluids":{"molten-copper":20.0}}
                            ])
                        }
                    } else if launch {
                        json!([
                            {"name":"foundry","type":"assembling-machine","x":441.5,"y":457.5,"recipe":"molten-copper-from-lava","status":"full_output","output":{"stone":50},"fluids":{"lava":2000.0}},
                            {"name":"foundry","type":"assembling-machine","x":462.5,"y":457.5,"recipe":"molten-iron-from-lava","status":"full_output","output":{"stone":50},"fluids":{"lava":2000.0}},
                            {"name":"foundry","type":"assembling-machine","x":452.5,"y":455.5,"recipe":"casting-copper-cable","status":"fluid_ingredient_shortage","output":{},"fluids":{}},
                            {"name":"foundry","type":"assembling-machine","x":473.5,"y":455.5,"recipe":"casting-iron","status":"fluid_ingredient_shortage","output":{},"fluids":{}},
                            {"name":"foundry","type":"assembling-machine","x":602.5,"y":456.5,"recipe":"casting-low-density-structure","status":"fluid_ingredient_shortage","output":{},"fluids":{}}
                        ])
                    } else {
                        json!([
                            {"name":"foundry","type":"assembling-machine","x":-391.5,"y":403.5,"recipe":"molten-copper-from-lava","status":"full_output","output":{"stone":49},"fluids":{"lava":2000.0}},
                            {"name":"foundry","type":"assembling-machine","x":-370.5,"y":403.5,"recipe":"molten-iron-from-lava","status":"full_output","output":{"stone":49},"fluids":{"lava":2000.0}},
                            {"name":"foundry","type":"assembling-machine","x":-380.5,"y":401.5,"recipe":"casting-copper-cable","status":"fluid_ingredient_shortage","output":{},"fluids":{}},
                            {"name":"foundry","type":"assembling-machine","x":-359.5,"y":401.5,"recipe":"casting-iron","status":"fluid_ingredient_shortage","output":{},"fluids":{}},
                            {"name":"foundry","type":"assembling-machine","x":-350.5,"y":401.5,"recipe":"casting-iron-gear-wheel","status":"fluid_ingredient_shortage","output":{},"fluids":{}},
                            {"name":"foundry","type":"assembling-machine","x":-341.5,"y":401.5,"recipe":"casting-pipe","status":"fluid_ingredient_shortage","output":{},"fluids":{}},
                            {"name":"foundry","type":"assembling-machine","x":-332.5,"y":401.5,"recipe":"casting-steel","status":"fluid_ingredient_shortage","output":{},"fluids":{}}
                        ])
                    };
                    let _ = x0;
                    Ok(json!({"machines": rows, "tick": 1}))
                }
                "scan_area" => {
                    let a = args["area"].as_array().unwrap();
                    let x0 = a[0][0].as_i64().unwrap();
                    let y0 = a[0][1].as_i64().unwrap();
                    let x1 = a[1][0].as_i64().unwrap();
                    let y1 = a[1][1].as_i64().unwrap();
                    assert!(
                        (x1 - x0) <= 320 && (y1 - y0) <= 320,
                        "scan_area must stay local (got {}x{} for ({x0},{y0})..({x1},{y1}))",
                        x1 - x0,
                        y1 - y0
                    );
                    let mut rows = Vec::with_capacity((y1 - y0).max(1) as usize);
                    for y in y0..y1 {
                        let mut row = String::with_capacity((x1 - x0).max(1) as usize);
                        for x in x0..x1 {
                            let lava = if x0 > 0 {
                                (440..=480).contains(&x) && y <= 410
                            } else {
                                (-100..=-65).contains(&x) && y >= 411
                            };
                            row.push(if lava { 'L' } else { '.' });
                        }
                        rows.push(row);
                    }
                    Ok(json!({"x0": x0, "y0": y0, "rows": rows}))
                }
                "check_placement" => {
                    let ents = args["entities"].as_array().cloned().unwrap_or_default();
                    Ok(json!({
                        "preflight": {
                            "conflict": 0,
                            "player_block": 0,
                            "self_block": 0,
                            "exists": 0,
                            "ok": ents.len(),
                        },
                        "conflicts": [],
                    }))
                }
                "build" => {
                    let ents = args["entities"].as_array().cloned().unwrap_or_default();
                    let n = ents.len();
                    self.built.lock().unwrap().push(ents);
                    let mut jobs = self.jobs.lock().unwrap();
                    let jid = (jobs.len() + 1) as u64;
                    let label = args["label"].as_str().unwrap_or("").to_string();
                    jobs.push(json!({
                        "id": jid,
                        "state": "done",
                        "label": label,
                        "mode": args["mode"].as_str().unwrap_or("instant"),
                        "placed": n,
                        "built": n,
                        "failed": 0,
                        "counts": {"ok": n, "exists": 0, "conflict": 0},
                    }));
                    Ok(json!({"ok": true, "accepted": true, "job": jid, "state": "done", "built": n, "placed": n}))
                }
                other => Err(Error::Command(format!("unexpected stone lock mock call: {other}"))),
            }
        }
    }

    fn fixture_context(
        bridge: Arc<StoneLockBridge>,
    ) -> (LogisticsContext, std::path::PathBuf) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fai-vulcanus-stone-lock-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(dir.join("worlds")).unwrap();
        std::fs::write(dir.join("worlds").join("vulcanus.world.json"), FIXTURE).unwrap();
        let store = WorldStore::new(&dir, "vulcanus");
        let settings = Arc::new(RwLock::new(Settings {
            surface: "vulcanus".into(),
            state_file: dir.join("base_state.json"),
            ..Default::default()
        }));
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
            Some("bus-vulcanus-launch".into()),
            None,
        );
        (ctx, dir)
    }

    #[test]
    fn real_vulcanus_ledger_locked_stone_lines_get_lava_sinks_and_healthy_lines_build_nothing() {
        let bridge = Arc::new(StoneLockBridge {
            locked: true,
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let (ctx, dir) = fixture_context(bridge.clone());

        let launch_ctx = ctx.with_district("bus-vulcanus-launch");
        let first = check_scoped(&launch_ctx, true, Some("instant"), false).unwrap();
        let launch_report = &first["byproduct_repairs"][0];
        assert_eq!(
            launch_report["locked"].as_array().unwrap().len(),
            2,
            "launch must report both locked melters: {launch_report}"
        );
        assert_eq!(
            launch_report["repaired"][0]["module"], "p8:s33-stone-buffer",
            "launch detached stone buffer must receive a sink: {launch_report}"
        );
        assert_eq!(bridge.built.lock().unwrap().len(), 1);
        let batch = bridge.built.lock().unwrap()[0].clone();
        assert!(
            batch.iter().any(|e| e["n"] == "fast-inserter"),
            "lava sink must contain an inserter: {batch:?}"
        );
        assert!(
            batch.iter().any(|e| e["n"] == "fast-transport-belt"),
            "lava sink must extend a belt to the shore: {batch:?}"
        );

        let second = check_scoped(&launch_ctx, true, Some("instant"), false).unwrap();
        assert_eq!(
            second["byproduct_repairs"][0]["repaired"],
            json!([]),
            "second pass on launch must build nothing: {second}"
        );
        assert_eq!(bridge.built.lock().unwrap().len(), 1);

        let drill_ctx = ctx.with_district("bus-vulcanus-drill");
        let third = check_scoped(&drill_ctx, true, Some("instant"), false).unwrap();
        let drill_report = &third["byproduct_repairs"][0];
        assert_eq!(
            drill_report["locked"].as_array().unwrap().len(),
            2,
            "drill must report both locked melters: {drill_report}"
        );
        assert_eq!(
            drill_report["repaired"][0]["module"], "p5:s47-stone-buffer",
            "drill stone buffer must receive a sink: {drill_report}"
        );
        assert_eq!(bridge.built.lock().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);

        // Healthy lines: no locked producer -> zero builds.
        let healthy = Arc::new(StoneLockBridge {
            locked: false,
            built: Mutex::new(Vec::new()),
            jobs: Mutex::new(Vec::new()),
        });
        let (ctx2, dir2) = fixture_context(healthy.clone());
        let healthy_ctx = ctx2.with_district("bus-vulcanus-launch");
        let healthy_result = check_scoped(&healthy_ctx, true, Some("instant"), false).unwrap();
        assert_eq!(
            healthy_result["byproduct_repairs"][0]["locked"],
            json!([]),
            "healthy line must not be reported locked: {healthy_result}"
        );
        assert_eq!(
            healthy.built.lock().unwrap().len(),
            0,
            "healthy line must build nothing"
        );
        let _ = std::fs::remove_dir_all(&dir2);
    }
}
