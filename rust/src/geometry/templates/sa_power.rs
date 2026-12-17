use super::{
    base::{Layout, Port, E, N, S, W},
    fluids::{fluid_role, PIPE, PTG},
    production::Tiers,
    sa_machines::{add_heat_pipes, ensure_connected_power},
    solar::{ACC, CELL, SUBSTATION, SUB_AT},
};
use crate::core::{
    utils::{py_round, py_round0},
    Error, Result,
};
use crate::rules::GameData;
use serde::{Deserialize, Serialize};
use serde_json::json;

pub(super) const EXCHANGER: &str = "heat-exchanger";
pub(super) const TURBINE: &str = "steam-turbine";
pub(super) const HEAT_PIPE: &str = "heat-pipe";
pub(super) const WATER_PER_EXCHANGER: f64 = 10_000_000.0 / ((500.0 - 15.0) * 2_000.0);
const TURBINE_MW: f64 = 5.82;

#[derive(Deserialize, Serialize)]
pub(crate) struct SpacePower {
    pub target_mw: f64,
    #[serde(flatten)]
    pub tiers: Tiers,
    pub aquilo_heat: Option<bool>,
    #[serde(default = "yes")]
    pub use_collector: bool,
    pub fuel_item: Option<String>,
    pub long_inserter: Option<String>,
    #[serde(default)]
    pub acid_steam_engine: bool,
    #[serde(default)]
    pub acid_startup_solar: bool,
    /// Explicit lightning attractor count. Fulgora storms deliver far less
    /// average power per rod than its 1.5 MW peak rating, so large loads plan
    /// a realistic spread of attractors instead of only `target_mw / peak`.
    #[serde(default)]
    pub attractors: Option<i64>,
}

fn yes() -> bool {
    true
}

pub(super) fn wing_slots(count: i64) -> (Vec<i64>, Vec<i64>) {
    let mut x = 3;
    let mut machines = Vec::with_capacity(count as usize);
    let mut gaps = vec![x - 1];
    for i in 0..count {
        machines.push(x);
        x += 3;
        if i % 2 == 1 && i + 1 != count {
            gaps.push(x);
            x += 1;
        }
    }
    gaps.push(x);
    (machines, gaps)
}

fn units(rate: f64, max: i64) -> Result<i64> {
    let count = (rate - 1e-9).ceil().max(1.0);
    if !count.is_finite() || count > max as f64 {
        return Err(Error::Command(
            "目标功率超过单次施工范围，请分批规划发电设施".into(),
        ));
    }
    Ok(count as i64)
}

fn inlet(layout: &mut Layout, name: &str, item: &str, at: (i64, i64), d: i64, rate: f64) {
    layout
        .ports
        .push(Port::new("in", name, vec![item.into()], at.0, at.1, d, rate).external());
}

pub(crate) fn build(kind: &str, spec: &SpacePower, data: &GameData) -> Result<Layout> {
    if !spec.target_mw.is_finite() || spec.target_mw <= 0.0 {
        return Err(Error::Command("目标功率必须大于 0 MW".into()));
    }
    let mut layout = match kind {
        "vulcanus_acid_power" => acid(spec, data)?,
        "heating_tower_power" => heating_towers(spec, data)?,
        "fulgora_lightning_power" => lightning(spec, data)?,
        "fusion_power" => fusion(spec, data)?,
        _ => return Err(Error::Key(kind.into())),
    };
    let (w, h) = layout.size();
    layout.info.insert("width".into(), json!(w));
    layout.info.insert("height".into(), json!(h));
    layout.name = format!("{kind}:{}mw", spec.target_mw.ceil());
    Ok(layout)
}

fn acid(spec: &SpacePower, data: &GameData) -> Result<Layout> {
    let Tiers { belt, pole, .. } = &spec.tiers;
    let (generator, mw, steam_per_second) = if spec.acid_steam_engine {
        let stats = &data.power.steam_engine;
        ("steam-engine", stats.max_power_w / 1e6, stats.steam_per_s)
    } else {
        (TURBINE, TURBINE_MW, 60.0)
    };
    let columns = units(spec.target_mw / (2.0 * mw), 40)?;
    let generators = 2 * columns;
    let steam = generators as f64 * steam_per_second;
    let plants = ((steam / 1800.0).ceil() as i64).max(1);
    let (xs, gaps) = wing_slots(columns);
    let plants_x: Vec<_> = (0..plants).map(|i| 3 + 4 * i).collect();
    let last_plant = *plants_x.last().unwrap();
    let last = (xs.last().unwrap() + 2).max(last_plant + 2);
    let mut layout = Layout::default();
    layout.belt_line(
        data,
        belt,
        &(0..last_plant + 2).map(|x| (x, 0)).collect::<Vec<_>>(),
        E,
        "in",
    )?;
    inlet(
        &mut layout,
        "calcite",
        "calcite",
        (0, 0),
        E,
        steam / 10_000.0,
    );
    let acid = fluid_role("sulfuric-acid");
    let steam_role = fluid_role("steam");
    for x in 3..=last + 1 {
        layout.place(data, PIPE, x, 1, N, &acid)?;
    }
    inlet(
        &mut layout,
        "sulfuric-acid",
        "sulfuric-acid",
        (last + 1, 1),
        W,
        steam / 10.0,
    );
    let recipe = if data.recipes.contains_key("acid-neutralisation") {
        "acid-neutralisation"
    } else {
        "acid-neutralization"
    };
    for x in plants_x {
        layout.place_with(data, "chemical-plant", x, 3, N, "acid-steam", |e| {
            e.recipe = Some(recipe.into())
        })?;
        layout.place(data, PIPE, x, 2, N, &acid)?;
        layout.place(
            data,
            spec.long_inserter
                .as_deref()
                .unwrap_or("long-handed-inserter"),
            x + 1,
            2,
            N,
            "in",
        )?;
        layout.place(data, pole, x + 3, 4, N, "power")?;
    }
    for x in 3..=last {
        layout.place(data, PIPE, x, 6, N, &steam_role)?;
    }
    for x in xs {
        layout.place(data, generator, x, 7, N, "power-gen")?;
        layout.place(data, generator, x, 12, N, "power-gen")?;
    }
    for x in gaps {
        if !layout.occupied((x, 4)) {
            layout.place(data, pole, x, 4, N, "power")?;
        }
        layout.place(data, pole, x, 9, N, "power")?;
        layout.place(data, pole, x, 14, N, "power")?;
    }
    if spec.acid_startup_solar {
        for x in [3, 6] {
            layout.place(data, "solar-panel", x, 17, N, "power-gen")?;
        }
        layout.place(data, pole, 2, 18, N, "power")?;
        layout.place(data, pole, 6, 20, N, "power")?;
    }
    ensure_connected_power(&mut layout, data, pole)?;
    layout.info = json!({"kind":"vulcanus_acid_power","acid_steam_plants":plants,
        "turbines":if generator == TURBINE { generators } else { 0 },
        "generators":generators,"max_mw":py_round(generators as f64 * mw,2)})
    .as_object()
    .unwrap()
    .clone();
    Ok(layout)
}

fn heating_towers(spec: &SpacePower, data: &GameData) -> Result<Layout> {
    let Tiers {
        belt,
        inserter,
        pole,
    } = &spec.tiers;
    let aquilo = spec.aquilo_heat.unwrap_or(false);
    let base_towers = units(spec.target_mw / 40.0, 11)?;
    let exchangers = if aquilo {
        ((spec.target_mw / 10.0).ceil() as i64).clamp(2, 4 * base_towers)
    } else {
        4 * base_towers
    };
    let towers = if aquilo {
        base_towers.max(2).min(exchangers)
    } else {
        base_towers
    };
    let (xs, gaps) = wing_slots(exchangers);
    let last = xs.last().unwrap() + 2;
    let mut layout = Layout::default();
    for x in xs {
        layout.place(data, TURBINE, x, 0, N, "power-gen")?;
        layout.place(data, TURBINE, x, 5, N, "power-gen")?;
        layout.place(data, EXCHANGER, x, 10, N, "heat-exchanger")?;
    }
    let water = fluid_role("water");
    for &x in &gaps[1..gaps.len() - 1] {
        layout.place(data, PIPE, x, 11, N, &water)?;
    }
    layout.place(data, PIPE, last + 1, 11, N, &water)?;
    let water_rate = py_round(exchangers as f64 * WATER_PER_EXCHANGER, 2);
    inlet(&mut layout, "water", "water", (last + 1, 11), W, water_rate);
    for x in 3..=last {
        layout.place(data, HEAT_PIPE, x, 12, N, "heat")?;
    }
    let mut prev_tower = -1;
    let tower_stride = if aquilo { 3 } else { 4 };
    for i in 0..towers {
        let target = 2 + py_round0((i as f64 + 0.5) * (last - 2) as f64 / towers as f64);
        let x = if prev_tower < 0 {
            if aquilo && towers == 2 && exchangers == 2 { 3 } else { target.clamp(3, last - 2) }
        } else {
            target.clamp(3, last - 2).max(prev_tower + tower_stride)
        };
        layout.place(data, "heating-tower", x, 13, N, "heating-tower")?;
        let fuel_arm = if aquilo { "burner-inserter" } else { inserter.as_str() };
        layout.place_with(data, fuel_arm, x + 1, 16, S, "fuel", |ent| {
            if aquilo {
                // Thermostat gate: stop burning fuel once the steam power loop exceeds 540°C.
                ent.gate = Some((x + 1, 14, "signal-T".into(), 540));
            }
        })?;
        prev_tower = x;
    }
    layout.belt_line(
        data,
        belt,
        &(0..=(prev_tower + 2).max(5))
            .map(|x| (x, 17))
            .collect::<Vec<_>>(),
        E,
        "fuel",
    )?;
    let fuel = spec.fuel_item.as_deref().unwrap_or("rocket-fuel");
    let fuel_value = data.fuel_values.get(fuel).copied().unwrap_or(100_000_000.0);
    let fuel_rate = py_round(base_towers as f64 * 16_000_000.0 / fuel_value, 4);
    inlet(&mut layout, "fuel", fuel, (0, 17), E, fuel_rate);
    for (i, x) in gaps.iter().copied().enumerate() {
        if aquilo && i != 0 && i + 1 != gaps.len() {
            layout.place(data, pole, x - 1, -1, N, "power")?;
            layout.place(data, pole, x, 10, N, "power")?;
        } else {
            layout.place(data, pole, x, 2, N, "power")?;
            layout.place(data, pole, x, 7, N, "power")?;
        }
        for y in [16, 18] {
            if !layout.occupied((x, y)) {
                layout.place(data, pole, x, y, N, "power")?;
                break;
            }
        }
    }
    if aquilo {
        // Built-in black-start ice-melting chemical-plant plumbed straight into the west water
        // port of heat-exchanger(3, 10) and heated by the 540°C power loop itself. It melts
        // starter native ice into water before the bus even thaws, spinning up 500°C steam
        // turbines on tick 1 of crossing 500°C.
        if data.recipes.contains_key("ice-melting") && data.machines.contains_key("chemical-plant") {
            layout.place_with(data, "chemical-plant", -1, 8, N, "starter-water", |ent| {
                ent.recipe = Some("ice-melting".into());
            })?;
            for wx in -1..=2 {
                layout.place(data, PIPE, wx, 11, N, &water)?;
            }
            for hx in -1..=2 {
                layout.place(data, HEAT_PIPE, hx, 12, N, "heat")?;
            }
        }
        // Starter fuel buffer chest feeding onto the fuel belt so initial drop-pod fuel
        // cleanly warms the isolated power loop straight past 500°C.
        layout.place(data, "wooden-chest", 1, 19, N, "fuel-buffer")?;
        layout.place(data, "burner-inserter", 1, 18, S, "fuel-buffer")?;
        if !layout.occupied((2, 20)) {
            layout.place(data, pole, 2, 20, N, "power")?;
        }
        // Aquilo black-start micro-solar (1% solar -> 24 panels = 14.4 kW): solar panels
        // never freeze, provide immediate gen_ready>0 for grid linkage, and power initial
        // ice-melting + fuel inserters until steam turbines spin up at 500°C.
        let max_sx = (last + 1).max(15);
        for row_y in [21, 25, 29, 33, 37, 41] {
            let mut sx = 0;
            while sx + 3 <= max_sx + 3 {
                if !((sx..sx + 3).any(|tx| (row_y..row_y + 3).any(|ty| layout.occupied((tx, ty))))) {
                    layout.place(data, "solar-panel", sx, row_y, N, "power-gen")?;
                }
                sx += 3;
            }
        }
        for py in [24, 28, 32, 36, 40] {
            let mut px = 2;
            while px <= max_sx + 2 {
                if !layout.occupied((px, py)) {
                    layout.place(data, pole, px, py, N, "power")?;
                }
                px += 5;
            }
            let edge = max_sx + 1;
            if !layout.occupied((edge, py)) {
                layout.place(data, pole, edge, py, N, "power")?;
            }
        }
    }
    ensure_connected_power(&mut layout, data, pole)?;
    if spec.aquilo_heat.unwrap_or(false) {
        layout = add_heat_pipes(&layout, data)?;
    }
    layout.info.extend(
        json!({"kind":"heating_tower_power","heating_towers":towers,
        "heat_exchangers":exchangers,"turbines":exchangers*2,"max_mw":towers as f64*40.0,
        "water_per_s":water_rate,"fuel_per_s":fuel_rate})
        .as_object()
        .unwrap()
        .clone(),
    );
    Ok(layout)
}

fn lightning(spec: &SpacePower, data: &GameData) -> Result<Layout> {
    let (attractor, per_attractor) = if spec.use_collector {
        ("lightning-collector", 3.0)
    } else {
        ("lightning-rod", 1.5)
    };
    // Fulgora can go ~140s between useful lightning recharge windows (day cycle is
    // 180s); 5 MJ/accumulator at 0.04 MW/acc gives 125s of buffer, plus the template's
    // unit margin and existing storage. The old 0.08 figure blacked out at night.
    const MW_PER_ACC: f64 = 0.04;
    let accumulators = units(spec.target_mw / MW_PER_ACC, 4000)?.max(20);
    let attractors = match spec.attractors {
        Some(n) if (1..=2000).contains(&n) => n,
        Some(_) => return Err(Error::Command("避雷针数量超出范围".into())),
        None => units(spec.target_mw / per_attractor, 150)?,
    };
    let use_substation = spec.tiers.pole == SUBSTATION && data.poles.contains_key(SUBSTATION);
    let mut layout = Layout::default();
    let (cells, placed_attractors) = if use_substation {
        let mut slots: Vec<_> = (0..CELL)
            .step_by(2)
            .flat_map(|y| (0..CELL).step_by(2).map(move |x| (x, y)))
            .filter(|&p| p != (SUB_AT, SUB_AT))
            .collect();
        let attractor_slots: &[(i64, i64)] = &[(6, 8), (10, 8), (8, 6), (8, 10)];
        let per_cell_slots = slots.len() as i64;
        let max_per_cell = attractor_slots.len() as i64;
        let cells = ((accumulators + attractors + per_cell_slots - 1) / per_cell_slots)
            .max((attractors + max_per_cell - 1) / max_per_cell)
            .max(1);
        let cols = (cells as f64).sqrt().ceil() as i64;
        let mut acc_left = accumulators;
        let mut att_left = attractors;
        for i in 0..cells {
            let (x, y) = (i % cols * CELL, i / cols * CELL);
            layout.place(data, SUBSTATION, x + SUB_AT, y + SUB_AT, N, "power")?;
            let rem_cells = cells - i;
            let here_att = ((att_left + rem_cells - 1) / rem_cells).min(max_per_cell);
            let mut taken = Vec::with_capacity(here_att as usize);
            for &(ax, ay) in attractor_slots.iter().take(here_att as usize) {
                layout.place(data, attractor, x + ax, y + ay, N, "lightning")?;
                taken.push((ax, ay));
            }
            att_left -= here_att;
            slots.retain(|p| !taken.contains(p));
            let placed_acc = acc_left.min(slots.len() as i64);
            for &(sx, sy) in slots.iter().take(placed_acc as usize) {
                layout.place(data, ACC, x + sx, y + sy, N, "accumulator")?;
            }
            acc_left -= placed_acc;
            slots.extend(taken);
        }
        ensure_connected_power(&mut layout, data, SUBSTATION)?;
        (cells, attractors)
    } else {
        // 6x6 compact pole cell: 1x1 pole at (2,2) covers [0,5)x[0,5), overlapping all eight
        // surrounding 2x2 slots and the interior (3,3) slot. Adjacent poles are 6 tiles apart,
        // within both small-electric-pole (7.5) and medium-electric-pole (9.0) wire distance.
        let pole = data
            .poles
            .get(&spec.tiers.pole)
            .filter(|p| p.size == (1, 1) && p.supply_distance >= 2.5 && p.wire_distance >= 6.0)
            .map(|_| spec.tiers.pole.as_str())
            .or_else(|| data.poles.contains_key("medium-electric-pole").then_some("medium-electric-pole"))
            .or_else(|| data.poles.contains_key("small-electric-pole").then_some("small-electric-pole"))
            .unwrap_or(SUBSTATION);
        let rod_is_1x1 = data.size_of(attractor).unwrap_or((1, 1)) == (1, 1);
        let ring: [(i64, i64); 8] = [
            (0, 0), (2, 0), (4, 0), (0, 2), (4, 2), (0, 4), (2, 4), (4, 4),
        ];
        let cells = if rod_is_1x1 {
            // Each 6x6 cell has eight 2x2 ring slots (accumulator or rod) plus
            // the free 1x1 center tile that only fits a rod.  Accumulators
            // must fit in the rings alone; every remaining ring slot plus the
            // center can hold a rod.
            let ring_cells = (accumulators + 7) / 8;
            let total_cells = (accumulators + attractors + 8) / 9;
            ring_cells.max(total_cells).max(1)
        } else {
            // Cells with a 2x2 collector hold 7 accumulators; other cells hold 8.
            let extra_acc = (accumulators - attractors * 7).max(0);
            attractors + (extra_acc + 7) / 8
        };
        let cols = (cells as f64).sqrt().ceil() as i64;
        let mut acc_left = accumulators;
        let mut att_placed = 0;
        if rod_is_1x1 {
            // Place every accumulator in a ring slot first; fill all remaining
            // ring slots and every 1x1 center with rods.  The cell count above
            // guarantees rings hold all accumulators and rings+centers hold all
            // rods, so the requested counts are placed exactly.
            let mut pending = 0i64;
            let total = accumulators + attractors;
            for i in 0..cells {
                let (x, y) = ((i % cols) * 6, (i / cols) * 6);
                layout.place(data, pole, x + 2, y + 2, N, "power")?;
                for &(sx, sy) in &ring {
                    if pending >= total {
                        break;
                    }
                    if acc_left > 0 {
                        layout.place(data, ACC, x + sx, y + sy, N, "accumulator")?;
                        acc_left -= 1;
                    } else if att_placed < attractors {
                        layout.place(data, attractor, x + sx, y + sy, N, "lightning")?;
                        att_placed += 1;
                    } else {
                        break;
                    }
                    pending += 1;
                }
                // Center (3,3) only fits a 1x1 rod, never a 2x2 accumulator.
                if pending < total && att_placed < attractors {
                    layout.place(data, attractor, x + 3, y + 3, N, "lightning")?;
                    att_placed += 1;
                    pending += 1;
                }
            }
            debug_assert_eq!(acc_left, 0, "all requested accumulators must be placed");
            debug_assert_eq!(att_placed, attractors, "all requested attractors must be placed");
        } else {
            for i in 0..cells {
                let (x, y) = ((i % cols) * 6, (i / cols) * 6);
                layout.place(data, pole, x + 2, y + 2, N, "power")?;
                // Spread lightning attractors evenly across cells for wider protection.
                let want_att = att_placed < attractors
                    && (i + 1) * attractors > att_placed * cells;
                let mut skip_first = false;
                if want_att {
                    layout.place(data, attractor, x, y, N, "lightning")?;
                    skip_first = true;
                    att_placed += 1;
                }
                let iter = ring.iter().skip(usize::from(skip_first));
                for &(sx, sy) in iter {
                    if acc_left <= 0 {
                        break;
                    }
                    layout.place(data, ACC, x + sx, y + sy, N, "accumulator")?;
                    acc_left -= 1;
                }
            }
        }
        ensure_connected_power(&mut layout, data, pole)?;
        (cells, att_placed)
    };
    let placed_accumulators = layout.entities.iter().filter(|e| e.name == ACC).count() as i64;
    layout.info = json!({"kind":"fulgora_lightning_power","attractor":attractor,
        "attractors":placed_attractors,"accumulators":placed_accumulators,"requested_accumulators":accumulators,"cells":cells,
        "max_mw":py_round((placed_attractors as f64*per_attractor).min(placed_accumulators as f64*MW_PER_ACC),2)})
    .as_object()
    .unwrap()
    .clone();
    Ok(layout)
}

fn fusion(spec: &SpacePower, data: &GameData) -> Result<Layout> {
    let Tiers {
        belt,
        inserter,
        pole,
    } = &spec.tiers;
    let pole = if pole == "small-electric-pole" && data.poles.contains_key("medium-electric-pole") {
        "medium-electric-pole"
    } else {
        pole.as_str()
    };
    let units = units(spec.target_mw / 100.0, 10)?;
    let (hot, cold) = (
        fluid_role("fluoroketone-hot"),
        fluid_role("fluoroketone-cold"),
    );
    let mut layout = Layout::default();
    for i in 0..units {
        let x = 13 * i;
        layout.place(data, "fusion-reactor", x + 4, 15, N, "fusion-reactor")?;
        for offset in [3, 8] {
            layout.place(
                data,
                "fusion-generator",
                x + offset,
                10,
                N,
                "fusion-generator",
            )?;
        }
        for offset in 5..=8 {
            layout.place(data, PIPE, x + offset, 9, N, &hot)?;
        }
        layout.place(data, PIPE, x + 5, 8, N, &hot)?;
        layout.place_with(data, "cryogenic-plant", x + 5, 3, N, "fusion-cooler", |e| {
            e.recipe = Some("fluoroketone-cooling".into());
        })?;
        if i > 0 {
            layout.place(data, PTG, x - 7, 2, W, &cold)?;
            layout.place(data, PTG, x, 2, E, &cold)?;
        }
        for offset in 1..=5 {
            layout.place(data, PIPE, x + offset, 2, N, &cold)?;
        }
        layout.place(data, PTG, x + 1, 3, N, &cold)?;
        layout.place(data, PTG, x + 1, 13, S, &cold)?;
        for (dx, y) in [(1, 14), (1, 15), (1, 16), (2, 16), (3, 16)] {
            layout.place(data, PIPE, x + dx, y, N, &cold)?;
        }
        layout.place(data, inserter, x + 6, 21, S, "fuel")?;
        for (dx, y) in [(10, 5), (6, 12), (10, 18)] {
            layout.place(data, pole, x + dx, y, N, "power")?;
        }
    }
    layout.place(data, PIPE, 0, 16, N, &cold)?;
    inlet(
        &mut layout,
        "fluoroketone-cold",
        "fluoroketone-cold",
        (0, 16),
        E,
        1.0,
    );
    layout.belt_line(
        data,
        belt,
        &(0..=(units - 1) * 13 + 7)
            .map(|x| (x, 22))
            .collect::<Vec<_>>(),
        E,
        "fuel",
    )?;
    let rate = units as f64 * 0.0025;
    inlet(&mut layout, "fuel", "fusion-power-cell", (0, 22), E, rate);
    ensure_connected_power(&mut layout, data, pole)?;
    if spec.aquilo_heat.unwrap_or(true) {
        layout = add_heat_pipes(&layout, data)?;
    }
    layout.info.extend(
        json!({"kind":"fusion_power","fusion_reactors":units,
        "fusion_generators":2*units,"coolers":units,"max_mw":units as f64*100.0,
        "fuel_per_s":rate})
        .as_object()
        .unwrap()
        .clone(),
    );
    Ok(layout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::templates::base::check_power;

    #[test]
    fn vulcanus_can_start_with_solar_panels_and_early_steam_engines() {
        let data = crate::rules::gamedata::bundled_space_age();
        let spec = SpacePower {
            target_mw: 11.65,
            tiers: Tiers::default(),
            aquilo_heat: None,
            use_collector: false,
            fuel_item: None,
            long_inserter: None,
            acid_steam_engine: true,
            acid_startup_solar: true,
            attractors: None,
        };
        let layout = build("vulcanus_acid_power", &spec, &data).unwrap();
        let counts = layout.count();
        assert_eq!(counts["steam-engine"], 14);
        assert_eq!(counts["solar-panel"], 2);
        assert!(!counts.contains_key("steam-turbine"));
        assert!(layout.collisions().is_empty(), "{:?}", layout.collisions());
        assert!(layout.info["max_mw"].as_f64().unwrap() >= spec.target_mw);
    }

    #[test]
    fn planet_power_layouts_have_intake_clearance_and_connected_power() {
        let data = crate::rules::gamedata::bundled_space_age();
        for (kind, heat) in [
            ("vulcanus_acid_power", false),
            ("heating_tower_power", false),
            ("fulgora_lightning_power", false),
            ("fusion_power", true),
        ] {
            let spec = SpacePower {
                target_mw: 10.0,
                aquilo_heat: Some(heat),
                use_collector: true,
                fuel_item: None,
                long_inserter: None,
                acid_steam_engine: false,
                acid_startup_solar: false,
                attractors: None,
                tiers: Tiers {
                    pole: "medium-electric-pole".into(),
                    ..Default::default()
                },
            };
            let layout = build(kind, &spec, &data).unwrap_or_else(|e| panic!("{kind}: {e}"));
            assert!(
                layout.collisions().is_empty(),
                "{kind}: {:?}",
                layout.collisions()
            );
            assert!(
                layout
                    .ports
                    .iter()
                    .all(|port| !layout.occupied(port.outside())),
                "{kind}"
            );
            let power = check_power(&layout, &data, &[]);
            assert_eq!(power.components, 1, "{kind}");
            assert!(power.unpowered.is_empty(), "{kind}: {:?}", power.unpowered);
        }
    }

    #[test]
    fn fulgora_lightning_works_without_substation_research_and_stays_compact() {
        let data = crate::rules::gamedata::bundled_space_age();
        for (pole, use_collector, mw) in [
            ("small-electric-pole", false, 1.8),
            ("small-electric-pole", false, 16.5),
            ("medium-electric-pole", false, 5.0),
            ("substation", true, 10.0),
        ] {
            let spec = SpacePower {
                target_mw: mw,
                aquilo_heat: Some(false),
                use_collector,
                fuel_item: None,
                long_inserter: None,
                acid_steam_engine: false,
                acid_startup_solar: false,
                attractors: None,
                tiers: Tiers {
                    pole: pole.into(),
                    ..Default::default()
                },
            };
            let layout = build("fulgora_lightning_power", &spec, &data).unwrap();
            assert!(layout.collisions().is_empty(), "{pole}: {:?}", layout.collisions());
            let power = check_power(&layout, &data, &[]);
            assert_eq!(power.components, 1, "{pole}");
            assert!(power.unpowered.is_empty(), "{pole}: {:?}", power.unpowered);
            let counts = layout.count();
            if pole != SUBSTATION {
                assert!(!counts.contains_key(SUBSTATION), "{pole} should not require substation");
                assert!(counts.contains_key(pole), "{pole} missing");
            }
            assert!(layout.info["max_mw"].as_f64().unwrap() >= mw - 1e-6);
            let (w, h) = layout.size();
            assert!(w <= 48 && h <= 48, "{pole} mw={mw} too large: {w}x{h}");
        }
    }

    #[test]
    fn fulgora_sink_power_explicit_attractors_fit_night_storage_and_share_cells() {
        let data = crate::rules::gamedata::bundled_space_age();
        let spec = SpacePower {
            target_mw: 3.27,
            aquilo_heat: Some(false),
            use_collector: false,
            fuel_item: None,
            long_inserter: None,
            acid_steam_engine: false,
            acid_startup_solar: false,
            attractors: Some(66),
            tiers: Tiers {
                belt: "fast-transport-belt".into(),
                inserter: "fast-inserter".into(),
                pole: "small-electric-pole".into(),
            },
        };
        let layout = build("fulgora_lightning_power", &spec, &data).unwrap();
        assert!(layout.collisions().is_empty(), "{:?}", layout.collisions());
        let power = check_power(&layout, &data, &[]);
        assert_eq!(power.components, 1);
        assert!(power.unpowered.is_empty(), "{:?}", power.unpowered);
        let counts = layout.count();
        assert_eq!(counts["lightning-rod"], 66);
        assert_eq!(counts["accumulator"], 82);
        assert!(layout.info["max_mw"].as_f64().unwrap() >= spec.target_mw);
        let (w, h) = layout.size();
        assert!(w <= 36 && h <= 36, "explicit-attractor layout too large: {w}x{h}");
    }

    #[test]
    fn aquilo_heating_tower_power_includes_heated_starter_ice_melter() {
        let data = crate::rules::gamedata::bundled_space_age();
        for mw in [9.6, 40.0] {
            let spec = SpacePower {
                target_mw: mw,
                aquilo_heat: Some(true),
                use_collector: false,
                fuel_item: Some("solid-fuel".into()),
                long_inserter: None,
                acid_steam_engine: false,
                acid_startup_solar: false,
                attractors: None,
                tiers: Tiers {
                    belt: "fast-transport-belt".into(),
                    inserter: "inserter".into(),
                    pole: "small-electric-pole".into(),
                },
            };
            let layout = build("heating_tower_power", &spec, &data).unwrap();
            assert!(layout.collisions().is_empty(), "mw={mw}: {:?}", layout.collisions());
            assert!(layout.ports.iter().all(|p| !layout.occupied(p.outside())), "mw={mw}");
            let power = check_power(&layout, &data, &[]);
            assert_eq!(power.components, 1, "mw={mw} power components");
            assert!(power.unpowered.is_empty(), "mw={mw} unpowered: {:?}", power.unpowered);
            let fl = crate::geometry::templates::fluids::check_sa_fluids(&layout.entities, &data, true);
            assert!(fl.ok(), "mw={mw} fluids: {:?}", fl);
            assert_eq!(layout.info["unheated"], json!(0), "mw={mw} unheated");
            assert_eq!(layout.info["heat_components"], json!(1), "mw={mw} heat components");
            assert!(
                layout.entities.iter().any(|e| {
                    e.name == "chemical-plant" && e.recipe.as_deref() == Some("ice-melting")
                }),
                "mw={mw} missing built-in starter ice-melting chemical-plant"
            );
        }
    }
    #[test]
    fn fulgora_explicit_attractors_place_all_requested_accumulators() {
        let data = crate::rules::gamedata::bundled_space_age();
        let spec = SpacePower {
            target_mw: 11.976,
            aquilo_heat: Some(false),
            use_collector: false,
            fuel_item: None,
            long_inserter: None,
            acid_steam_engine: false,
            acid_startup_solar: false,
            attractors: Some(240),
            tiers: Tiers {
                belt: "fast-transport-belt".into(),
                inserter: "fast-inserter".into(),
                pole: "small-electric-pole".into(),
            },
        };
        let layout = build("fulgora_lightning_power", &spec, &data).unwrap();
        let counts = layout.count();
        assert_eq!(counts["accumulator"], 300, "requested 300 accumulators must all be placed");
        assert_eq!(counts["lightning-rod"], 240);
        assert_eq!(layout.info["accumulators"], 300);
        assert_eq!(layout.info["requested_accumulators"], 300);
        assert!(layout.collisions().is_empty(), "{:?}", layout.collisions());
        let power = check_power(&layout, &data, &[]);
        assert_eq!(power.components, 1);
        assert!(power.unpowered.is_empty(), "{:?}", power.unpowered);
    }

}
