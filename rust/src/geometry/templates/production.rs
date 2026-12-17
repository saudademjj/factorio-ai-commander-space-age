use super::base::{Layout, Port, E, N, S, W};
use crate::core::{Error, Json, Result};
use crate::rules::GameData;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Tiers {
    pub belt: String,
    pub inserter: String,
    pub pole: String,
}
impl Default for Tiers {
    fn default() -> Self {
        Self {
            belt: "transport-belt".into(),
            inserter: "inserter".into(),
            pole: "small-electric-pole".into(),
        }
    }
}

fn column(
    lay: &mut Layout,
    data: &GameData,
    belt: &str,
    x: i64,
    rows: std::ops::Range<i64>,
    direction: i64,
    role: &str,
) -> Result<()> {
    let tiles: Vec<_> = rows.map(|y| (x, y)).collect();
    lay.belt_line(data, belt, &tiles, direction, role)
}

#[derive(Serialize, Deserialize)]
pub struct Smelting {
    pub product: String,
    pub furnaces: i64,
    pub furnace: String,
    pub fuel: String,
    pub modules: Vec<String>,
    pub beacons: bool,
    pub beacon_modules: Vec<String>,
    #[serde(default)]
    pub bus_inputs: bool,
    /// Feed both furnace columns from one external inlet through a splitter below the
    /// module, so one mine serves the whole module. Ignored where the layout cannot take it.
    #[serde(default)]
    pub shared_inlet: bool,
    /// Put every furnace in the west column. Narrow enough (7 tiles for 3x3 furnaces) to
    /// replace a two-column 2x2-furnace module in its own bus slot.
    #[serde(default)]
    pub one_side: bool,
    #[serde(flatten)]
    pub tiers: Tiers,
}

pub fn smelting(spec: Smelting, data: &GameData) -> Result<Layout> {
    smelting_ex(spec, data, false)
}

fn smelting_ex(spec: Smelting, data: &GameData, aquilo_heat: bool) -> Result<Layout> {
    let machine = data
        .machines
        .get(&spec.furnace)
        .ok_or_else(|| Error::Command(format!("没有熔炉 {}", spec.furnace)))?;
    let recipe = data
        .recipes
        .get(&spec.product)
        .ok_or_else(|| Error::Command(format!("没有配方 {}", spec.product)))?;
    if !recipe.categories.iter().any(|c| c == "smelting") || spec.furnaces < 1 {
        return Err(Error::Command(format!("无效的冶炼规格 {}", spec.product)));
    }
    let ore = &recipe.ingredients[0];
    let product = &recipe.products[0];
    let size = machine.size.0;
    let [na, nb] = if spec.one_side { [spec.furnaces, 0] } else { [(spec.furnaces + 1) / 2, spec.furnaces / 2] };
    let burner = machine.energy == "burner";
    let beacon = spec.beacons && !spec.beacon_modules.is_empty() && data.can_beacon(&spec.furnace);
    let separate = burner && spec.bus_inputs;
    let extra = if separate { 2 } else { 0 };
    let s = if beacon { 3 + extra } else { extra };
    let oa = s + 2 + size;
    let out = oa + 1;
    let ib = s + 6 + 2 * size;
    let speed = data.effect(
        &spec.modules,
        Some(&spec.furnace),
        Some(&spec.product),
        &spec.beacon_modules,
        None,
        usize::from(beacon),
    )?;
    let craft = machine.speed * speed.speed_mult() / recipe.time;
    let coal = if burner {
        machine.power_w.unwrap_or_default() * speed.power_mult() / data.fuel_values[&spec.fuel]
    } else {
        0.0
    };
    let ore_rate = craft * ore.amount;
    let out_rate = craft * product.amount * speed.out_mult();
    let tiers = &spec.tiers;
    let cap = data.inserters[&tiers.inserter].items_per_s(1);
    let double_in = size >= 3 && ore_rate > cap - 1e-9;
    let double_out = size >= 3 && out_rate > cap - 1e-9;
    let positions = |n| -> Vec<i64> {
        if !beacon || n == 0 {
            vec![]
        } else if n < 3 {
            vec![1]
        } else {
            (0..n).step_by(3).map(|g| 4 + 3 * g).collect()
        }
    };
    let ba = positions(na);
    let bb = positions(nb);
    let heated_rows = aquilo_heat && !burner && !beacon && !double_in && !double_out && size >= 3;
    let pitch = if heated_rows { size + 1 } else { size };
    let y_start = if heated_rows { 3 } else { 1 };
    let bottom = (y_start + (na - 1) * pitch + size)
        .max(3 + ba.last().copied().unwrap_or(-3))
        .max(3 + bb.last().copied().unwrap_or(-3));
    let mut lay = Layout::default();
    lay.name = format!("smelting:{}", spec.product);
    let belt_cap = data.belts.get(&tiers.belt).map(|b| b.items_per_s).unwrap_or_default();
    let shared = spec.shared_inlet
        && !spec.bus_inputs
        && !heated_rows
        && !beacon
        && nb > 0
        && spec.furnaces as f64 * (ore_rate + coal) <= belt_cap - 1e-9;
    let mut shared_items: Vec<String> = Vec::new();
    let mut shared_split: IndexMap<String, f64> = IndexMap::new();
    let mut shared_x: Vec<i64> = Vec::new();
    let ug = if heated_rows { Some(data.underground_for(&tiers.belt)?) } else { None };
    if let Some(ug_name) = ug.as_deref() {
        // Keep row y=2 and every inter-furnace row (y=6, 10, ...) open across vertical belts
        // so `add_heat_pipes` stays in y >= 0 with a single connected heat network.
        for k in (0..na).rev() {
            let iy = y_start + k * pitch + 1;
            lay.place(data, &tiers.belt, out, iy, N, "out")?;
            if k > 0 {
                lay.place_with(data, ug_name, out, iy - 1, N, "out", |e| e.ug = Some("input".into()))?;
                lay.place_with(data, ug_name, out, iy - 3, N, "out", |e| e.ug = Some("output".into()))?;
            }
        }
        lay.place_with(data, ug_name, out, 3, N, "out", |e| e.ug = Some("input".into()))?;
        lay.place_with(data, ug_name, out, 1, N, "out", |e| e.ug = Some("output".into()))?;
        lay.place(data, &tiers.belt, out, 0, N, "out")?;
    } else {
        let out_end = 2 + (na - 1) * size + if double_out { 2 } else { 0 };
        column(
            &mut lay,
            data,
            &tiers.belt,
            out,
            0..out_end,
            N,
            "out",
        )?;
    }
    for (side, (n, inlet, furnace, input_arm, output_arm, arms, beacons, beacon_x)) in [
        (na, s, s + 2, s + 1, oa, W, ba, 0),
        (nb, ib, s + 5 + size, ib - 1, out + 1, E, bb, ib + 1 + extra),
    ]
    .into_iter()
    .enumerate()
    {
        if n == 0 {
            continue;
        }
        if spec.bus_inputs && !burner {
            if let Some(ug_name) = ug.as_deref() {
                lay.place(data, &tiers.belt, inlet, 0, S, "in")?;
                lay.place_with(data, ug_name, inlet, 1, S, "in", |e| e.ug = Some("input".into()))?;
                lay.place_with(data, ug_name, inlet, 3, S, "in", |e| e.ug = Some("output".into()))?;
                for k in 0..n {
                    let iy = y_start + k * pitch + 1;
                    lay.place(data, &tiers.belt, inlet, iy, S, "in")?;
                    if k + 1 < n {
                        lay.place_with(data, ug_name, inlet, iy + 1, S, "in", |e| e.ug = Some("input".into()))?;
                        lay.place_with(data, ug_name, inlet, iy + 3, S, "in", |e| e.ug = Some("output".into()))?;
                    }
                }
            } else {
                column(&mut lay, data, &tiers.belt, inlet, 0..bottom + 1, S, "in")?;
            }
        } else {
            column(&mut lay, data, &tiers.belt, inlet, 1..bottom + 1 + i64::from(separate), N, "in")?;
        }
        let mut last = 0;
        for k in 0..n {
            let y = y_start + k * pitch;
            lay.place_with(data, &spec.furnace, furnace, y, N, "", |ent| {
                ent.smelts = Some(spec.product.clone());
                if !spec.modules.is_empty() {
                    ent.modules = Some(spec.modules.clone());
                }
            })?;
            if heated_rows {
                // Inserters sit at y+1 (aligned with normal belt tiles between underground gaps),
                // poles at y, leaving row y=2 and every inter-furnace row y+3 open for heat-pipes.
                lay.place(data, &tiers.inserter, input_arm, y + 1, arms, "")?;
                lay.place(data, &tiers.inserter, output_arm, y + 1, arms, "")?;
                lay.place(data, &tiers.pole, input_arm, y, N, "power")?;
                if side == 0 {
                    lay.place(data, &tiers.pole, output_arm, y, N, "power")?;
                }
                last = y;
            } else {
                lay.place(data, &tiers.inserter, input_arm, y, arms, "")?;
                lay.place(data, &tiers.inserter, output_arm, y, arms, "")?;
                if double_in {
                    lay.place(data, &tiers.inserter, input_arm, y + 2, arms, "")?;
                }
                if double_out {
                    lay.place(data, &tiers.inserter, output_arm, y + 2, arms, "")?;
                }
                if k % 2 == 0 || double_in || double_out || beacon {
                    lay.place(data, &tiers.pole, input_arm, y + 1, N, "power")?;
                    if side == 0 {
                        lay.place(data, &tiers.pole, output_arm, y + 1, N, "power")?;
                    }
                    last = y + 1;
                }
            }
        }
        for &by in &beacons {
            lay.place_with(data, "beacon", beacon_x, by, N, "beacon", |e| {
                e.modules = Some(spec.beacon_modules.clone())
            })?;
        }
        if let Some(end) = beacons
            .last()
            .map(|&by| by + 1)
            .filter(|&end| end > last + 2)
        {
            while last < end {
                last = (last + 6).min(end);
                lay.place(data, &tiers.pole, input_arm, last, N, "power")?;
            }
        }
        let name = if side == 0 { "in_a" } else { "in_b" };
        if separate {
            // Meet on opposite sides of the junction so ore cannot fill the fuel lane.
            let offset = if side == 0 { -1 } else { 1 };
            let toward = if side == 0 { E } else { W };
            let away = if side == 0 { W } else { E };
            let ore_x = inlet + offset;
            let fuel_x = inlet + 2 * offset;
            let mix = bottom + 1;
            column(&mut lay, data, &tiers.belt, ore_x, 0..mix, S, "ore")?;
            lay.place(data, &tiers.belt, ore_x, mix, toward, "ore")?;
            column(&mut lay, data, &tiers.belt, fuel_x, 0..mix + 1, S, "fuel")?;
            for x in [fuel_x, ore_x, inlet] {
                lay.place(data, &tiers.belt, x, mix + 1, toward, "fuel")?;
            }
            lay.place(data, &tiers.belt, inlet - offset, mix + 1, N, "fuel")?;
            lay.place(data, &tiers.belt, inlet - offset, mix, away, "fuel")?;
            lay.ports.push(Port::new("in", name, vec![ore.name.clone()], ore_x, 0, S, n as f64 * ore_rate));
            lay.ports.push(Port::new("in", &format!("{name}:fuel"), vec![spec.fuel.clone()], fuel_x, 0, S, n as f64 * coal));
            continue;
        }
        if spec.bus_inputs {
            lay.ports.push(Port::new("in", name, vec![ore.name.clone()], inlet, 0, S, n as f64 * ore_rate));
            continue;
        }
        let mut items = vec![ore.name.clone()];
        let mut split = IndexMap::from([(ore.name.clone(), n as f64 * ore_rate)]);
        if burner {
            items.push(spec.fuel.clone());
            split.insert(spec.fuel.clone(), n as f64 * coal);
        }
        if shared {
            shared_items = items;
            for (item, rate) in split {
                *shared_split.entry(item).or_default() += rate;
            }
            shared_x.push(inlet);
            continue;
        }
        let mut port = Port::new(
            "in",
            name,
            items,
            inlet,
            bottom,
            N,
            n as f64 * (ore_rate + coal),
        )
        .external();
        port.split = split;
        lay.ports.push(port);
    }
    if shared {
        // Below the furnace columns: one inlet runs north into a splitter whose halves turn
        // west and east along `row` and up into the two inlet columns. Splitters and curves
        // keep both lanes, so a mixed ore+coal belt reaches every furnace.
        let (xa, xb) = (shared_x[0], shared_x[1]);
        let m = (xa + xb) / 2;
        let row = bottom + 2;
        let belt = &tiers.belt;
        for x in [xa, xb] {
            lay.place(data, belt, x, bottom + 1, N, "in")?;
            lay.place(data, belt, x, row, N, "in")?;
        }
        for x in xa + 1..=m {
            lay.place(data, belt, x, row, W, "in")?;
        }
        for x in m + 1..xb {
            lay.place(data, belt, x, row, E, "in")?;
        }
        lay.place(data, &data.splitter_for(belt)?, m, row + 1, N, "in")?;
        lay.place(data, belt, m, row + 2, N, "in")?;
        let mut port = Port::new("in", "in", shared_items, m, row + 2, N, spec.furnaces as f64 * (ore_rate + coal)).external();
        port.split = shared_split;
        lay.ports.push(port);
    }
    lay.ports.push(Port::new(
        "out",
        "out",
        vec![spec.product.clone()],
        out,
        0,
        N,
        out_rate * spec.furnaces as f64,
    ));
    lay.info =
        json!({"kind":"smelting","furnaces":spec.furnaces,"rate":out_rate*spec.furnaces as f64,
        "ore":ore.name,"fuel_per_s":coal*spec.furnaces as f64})
        .as_object()
        .unwrap()
        .clone();
    Ok(lay)
}

#[derive(Serialize, Deserialize)]
pub struct Stage {
    pub west: String,
    pub east: Option<String>,
    pub n_west: i64,
    pub n_east: i64,
}

#[derive(Serialize, Deserialize)]
pub struct Chain {
    pub product: String,
    pub rate: f64,
    pub stages: Vec<Stage>,
    pub x_items: Vec<String>,
    pub y_items: Vec<String>,
    #[serde(default)]
    pub z_items: Vec<String>,
    pub x_rates: IndexMap<String, f64>,
    pub y_rates: IndexMap<String, f64>,
    #[serde(default)]
    pub z_rates: IndexMap<String, f64>,
    pub assembler: String,
    pub long_inserter: String,
    pub out_inserter: String,
    pub modules: IndexMap<String, Vec<String>>,
    pub beacons: bool,
    pub beacon_modules: Vec<String>,
    #[serde(default)]
    pub aquilo_heat: bool,
    #[serde(flatten)]
    pub tiers: Tiers,
}

pub fn chain(spec: Chain, data: &GameData) -> Result<Layout> {
    let t = &spec.tiers;
    let ug = data.underground_for(&t.belt)?;
    let has_z = !spec.z_items.is_empty();
    let beacon =
        spec.beacons && !spec.beacon_modules.is_empty() && data.can_beacon(&spec.assembler) && !has_z;
    let shift = (if beacon { 3 } else { 0 }) + (if has_z { 2 } else { 0 });
    let [ow, iow, mw, iw, x, y, ie, me, ioe, oe] =
        [1, 2, 3, 6, 7, 8, 9, 10, 13, 14].map(|c| c + shift);
    let mut lay = Layout::default();
    lay.name = format!("assembler:{}", spec.product);
    let x_two = spec.x_items.len() == 2;
    let has_y = !spec.y_items.is_empty();
    let mut belt = |name: &str, item: &str, points: &[(i64, i64, i64)], rate: f64| -> Result<()> {
        for &(x, y, d) in points {
            lay.place(data, &t.belt, x, y, d, "feed")?;
        }
        lay.ports.push(Port::new(
            "in",
            name,
            vec![item.into()],
            points[0].0,
            0,
            S,
            rate,
        ));
        Ok(())
    };
    if let Some(item) = spec.z_items.first() {
        if spec.z_items.len() == 1 {
            belt("z", item, &[(2, 0, S), (2, 1, S), (2, 2, S), (2, 3, S)], spec.z_rates[item])?;
        } else {
            belt("z_west", item, &[(1, 0, S), (1, 1, E)], spec.z_rates[item])?;
            let item2 = &spec.z_items[1];
            belt("z_east", item2, &[(3, 0, S), (3, 1, W)], spec.z_rates[item2])?;
        }
    }
    let aquilo_feed_bridge = spec.aquilo_heat && (x_two || has_y);
    if let Some(item) = spec.x_items.first() {
        if aquilo_feed_bridge {
            // Bridge x_west over row y=2 (below, after `belt` borrow ends) so (x, 2)/(ie, 2)
            // never become trapped pockets around the y-belt underground entrance on Aquilo.
            belt("x_west", item, &[(iw, 0, S)], spec.x_rates[item])?;
        } else {
            belt(
                "x_west",
                item,
                &[(iw, 0, S), (iw, 1, S), (iw, 2, S), (iw, 3, E)],
                spec.x_rates[item],
            )?;
        }
    }
    if x_two {
        let item = &spec.x_items[1];
        if spec.aquilo_heat {
            belt("x_east", item, &[(me, 0, S)], spec.x_rates[item])?;
        } else {
            belt(
                "x_east",
                item,
                &[
                    (me, 0, S),
                    (me, 1, S),
                    (me, 2, S),
                    (me, 3, W),
                    (ie, 3, W),
                    (y, 3, W),
                ],
                spec.x_rates[item],
            )?;
        }
    }
    if let Some(item) = spec.y_items.first() {
        if spec.y_items.len() == 1 {
            belt("y", item, &[(y, 0, S)], spec.y_rates[item])?;
        } else {
            belt("y_west", item, &[(x, 0, S), (x, 1, E)], spec.y_rates[item])?;
            let item = &spec.y_items[1];
            belt(
                "y_east",
                item,
                &[(ie, 0, S), (ie, 1, W)],
                spec.y_rates[item],
            )?;
        }
        lay.place(data, &t.belt, y, 1, S, "y")?;
        if x_two {
            let out_row = if spec.aquilo_heat { 5 } else { 4 };
            for (row, kind) in [(2, "input"), (out_row, "output")] {
                lay.place_with(data, &ug, y, row, S, "y", |e| e.ug = Some(kind.into()))?;
            }
        } else {
            let y_end = if spec.aquilo_heat { 5 } else { 4 };
            column(&mut lay, data, &t.belt, y, 2..y_end, S, "y")?;
        }
    }
    if aquilo_feed_bridge && !spec.x_items.is_empty() {
        lay.place_with(data, &ug, iw, 1, S, "feed", |e| e.ug = Some("input".into()))?;
        lay.place_with(data, &ug, iw, 3, S, "feed", |e| e.ug = Some("output".into()))?;
        lay.place(data, &t.belt, iw, 4, E, "feed")?;
    }
    if spec.aquilo_heat && x_two {
        lay.place_with(data, &ug, me, 1, S, "feed", |e| e.ug = Some("input".into()))?;
        lay.place_with(data, &ug, me, 3, S, "feed", |e| e.ug = Some("output".into()))?;
        for &(bx, by) in &[(me, 4), (ie, 4), (y, 4)] {
            lay.place(data, &t.belt, bx, by, W, "feed")?;
        }
    }
    if spec.z_items.len() >= 2 {
        let z_end = if spec.aquilo_heat { 5 } else { 4 };
        column(&mut lay, data, &t.belt, 2, 1..z_end, S, "z")?;
    }
    if !spec.x_items.is_empty() {
        let x_row = if spec.aquilo_heat && (x_two || has_y) { 4 } else { 3 };
        lay.place(data, &t.belt, x, x_row, S, "x")?;
    }
    lay.place(data, &t.pole, iow, 1, N, "power")?;
    if spec.stages.first().is_some_and(|s| s.n_east > 0) {
        lay.place(data, &t.pole, ioe, 1, N, "power")?;
    }
    let mut begin = if spec.aquilo_heat { 7 } else { 4 };
    let pitch = if spec.aquilo_heat { 5 } else { 3 };
    let mut aquilo_door_rows: std::collections::BTreeSet<i64> = std::collections::BTreeSet::new();
    let mut in_x = spec.x_items.clone();
    for (i, stage) in spec.stages.iter().enumerate() {
        let west = &data.recipes[&stage.west];
        let east_name = stage.east.as_ref().unwrap_or(&stage.west);
        let last = i + 1 == spec.stages.len();
        let mut end = begin + pitch * stage.n_west.max(stage.n_east) - 1;
        if beacon {
            for n in [stage.n_west, stage.n_east] {
                if n >= 3 {
                    end = end.max(begin + 9 * ((n - 1) / 3) + 5);
                }
            }
        }
        let x_start = if i == 0 {
            if spec.aquilo_heat && (x_two || has_y) { 5 } else { 4 }
        } else if spec.aquilo_heat {
            begin - 1
        } else {
            begin
        };
        column(&mut lay, data, &t.belt, x, x_start..end + 1, S, "x")?;
        if has_y {
            let start = if i == 0 {
                if spec.aquilo_heat {
                    if x_two { 6 } else { 5 }
                } else if x_two {
                    5
                } else {
                    4
                }
            } else if spec.aquilo_heat {
                begin
            } else {
                begin + 1
            };
            column(&mut lay, data, &t.belt, y, start..end + 1, S, "y")?;
        }
        if has_z {
            let z_start = if i == 0 {
                if spec.aquilo_heat { 5 } else { 4 }
            } else {
                begin
            };
            column(&mut lay, data, &t.belt, 2, z_start..end + 1, S, "z")?;
        }
        for (name, n, m, inside, outside, outbelt, bx, dir, x_near) in [
            (&stage.west, stage.n_west, mw, iw, iow, ow, 1, E, true),
            (east_name, stage.n_east, me, ie, ioe, oe, oe + 1, W, false),
        ] {
            if n == 0 {
                continue;
            }
            let recipe = data
                .recipes
                .get(name)
                .ok_or_else(|| Error::Command(format!("没有配方 {name}")))?;
            let x_in = recipe.ingredients.iter().any(|a| in_x.contains(&a.name));
            let y_in = recipe
                .ingredients
                .iter()
                .any(|a| spec.y_items.contains(&a.name));
            let z_in = x_near
                && recipe
                    .ingredients
                    .iter()
                    .any(|a| spec.z_items.contains(&a.name));
            for a in &recipe.ingredients {
                if !in_x.contains(&a.name)
                    && !spec.y_items.contains(&a.name)
                    && !(x_near && spec.z_items.contains(&a.name))
                {
                    return Err(Error::Command(format!("{name} 缺少 {} 入口", a.name)));
                }
            }
            for k in 0..n {
                let row = begin + pitch * k;
                lay.place_with(data, &spec.assembler, m, row, N, "", |e| {
                    e.recipe = Some(name.clone());
                    e.modules = spec.modules.get(name).filter(|x| !x.is_empty()).cloned();
                })?;
                if if x_near { x_in } else { y_in } {
                    lay.place(data, &t.inserter, inside, row, dir, "")?;
                }
                if if x_near { y_in } else { x_in } {
                    lay.place(data, &spec.long_inserter, inside, row + 1, dir, "")?;
                }
                if z_in {
                    lay.place(data, &spec.long_inserter, outside, row + 1, W, "")?;
                }
                lay.place(data, &spec.out_inserter, outside, row, dir, "")?;
                if spec.aquilo_heat {
                    // On Aquilo, place the row pole at (m + 1, row - 1) instead of blocking
                    // `(inside, row + 2)` / `(outside, row + 2)` so every inserter and central
                    // belt connects to one continuous heat-pipe network across `row + 3`.
                    lay.place(data, &t.pole, m + 1, row - 1, N, "power")?;
                } else {
                    for col in [inside, outside] {
                        lay.place(data, &t.pole, col, row + 2, N, "power")?;
                    }
                }
            }
            if beacon {
                for g in (0..n).step_by(3) {
                    let by = if n < 3 { begin } else { begin + 3 * g + 3 };
                    lay.place_with(data, "beacon", bx, by, N, "beacon", |e| {
                        e.modules = Some(spec.beacon_modules.clone())
                    })?;
                }
            }
            if spec.aquilo_heat {
                // Leave a 1-tile underground heat-pipe door at `row + 3` on every output belt
                // so multi-machine west/east chambers connect straight out to the perimeter.
                let mut doors: std::collections::BTreeSet<i64> = std::collections::BTreeSet::new();
                for k in 0..n {
                    let door_y = begin + pitch * k + 3;
                    doors.insert(door_y);
                    aquilo_door_rows.insert(door_y);
                }
                for ry in begin..end + 2 {
                    if doors.contains(&ry) {
                        continue;
                    } else if doors.contains(&(ry + 1)) {
                        lay.place_with(data, &ug, outbelt, ry, S, "out", |e| e.ug = Some("input".into()))?;
                    } else if doors.contains(&(ry - 1)) {
                        lay.place_with(data, &ug, outbelt, ry, S, "out", |e| e.ug = Some("output".into()))?;
                    } else {
                        lay.place(data, &t.belt, outbelt, ry, S, "out")?;
                    }
                }
            } else {
                column(&mut lay, data, &t.belt, outbelt, begin..end + 2, S, "out")?;
            }
        }
        let bottom = end + 2;
        in_x = west.products.iter().map(|a| a.name.clone()).collect();
        if east_name != &stage.west {
            for a in &data.recipes[east_name].products {
                if !in_x.contains(&a.name) {
                    in_x.push(a.name.clone());
                }
            }
        }
        if last {
            let outer = if stage.n_east > 0 { oe } else { ow };
            lay.belt_line(
                data,
                &t.belt,
                &(1..=outer).map(|x| (x, bottom)).collect::<Vec<_>>(),
                W,
                "merge",
            )?;
            if spec.aquilo_heat && !aquilo_door_rows.is_empty() {
                for ry in 0..bottom + 1 {
                    if aquilo_door_rows.contains(&ry) {
                        continue;
                    } else if aquilo_door_rows.contains(&(ry - 1)) {
                        lay.place_with(data, &ug, 0, ry, N, "return", |e| e.ug = Some("input".into()))?;
                    } else if aquilo_door_rows.contains(&(ry + 1)) {
                        lay.place_with(data, &ug, 0, ry, N, "return", |e| e.ug = Some("output".into()))?;
                    } else {
                        lay.place(data, &t.belt, 0, ry, N, "return")?;
                    }
                }
            } else {
                column(&mut lay, data, &t.belt, 0, 0..bottom + 1, N, "return")?;
            }
            lay.ports
                .push(Port::new("out", "out", in_x.clone(), 0, 0, N, spec.rate));
        } else {
            if stage.n_west > 0 {
                lay.belt_line(
                    data,
                    &t.belt,
                    &(ow..x).map(|x| (x, bottom)).collect::<Vec<_>>(),
                    E,
                    "merge",
                )?;
            }
            if stage.n_east > 0 {
                lay.belt_line(
                    data,
                    &t.belt,
                    &(x + 1..=oe).map(|x| (x, bottom)).collect::<Vec<_>>(),
                    W,
                    "merge",
                )?;
            }
            lay.place(data, &t.belt, x, bottom, S, "x")?;
            if has_y {
                for (row, kind) in [(end + 1, "input"), (bottom + 1, "output")] {
                    lay.place_with(data, &ug, y, row, S, "y", |e| e.ug = Some(kind.into()))?;
                }
            }
        }
        begin = if spec.aquilo_heat { bottom + 2 } else { bottom + 1 };
    }
    lay.info = json!({"kind":"assembler_chain","product":spec.product,"rate":spec.rate,
        "stages":spec.stages,"x_items":spec.x_items,"y_items":spec.y_items})
    .as_object()
    .unwrap()
    .clone();
    if !spec.z_items.is_empty() {
        lay.info.insert("z_items".into(), json!(spec.z_items));
    }
    if spec.aquilo_heat {
        lay = open_aquilo_north_corridor(&lay, &t.belt, data)?;
        lay = super::sa_machines::add_heat_pipes(&lay, data)?;
    }
    Ok(lay)
}

#[derive(Serialize, Deserialize)]
pub struct Labs {
    pub labs: i64,
    pub packs: Vec<String>,
    pub rates: IndexMap<String, f64>,
    pub chain_inserter: String,
    #[serde(flatten)]
    pub tiers: Tiers,
}

pub fn labs(spec: Labs, data: &GameData) -> Result<Layout> {
    if spec.packs.len() > 6 || spec.packs.iter().any(|p| p == "agricultural-science-pack") {
        return super::biolab::build_standard(spec, data);
    }
    if spec.labs < 1 {
        return Err(Error::Command("研究中心阵列需要 1–6 种科技包".into()));
    }
    let t = &spec.tiers;
    let mut lay = Layout::default();
    lay.name = "lab_chain".into();
    for (i, pack) in spec.packs.iter().enumerate() {
        let i = i as i64;
        let x = if i < 3 { 5 + i } else { 5 - i };
        if i < 3 {
            lay.place(data, &t.belt, x, 0, S, "in")?;
            lay.place(data, &t.inserter, x, 1, N, "")?;
        } else {
            let y = i - 1;
            column(&mut lay, data, &t.belt, x, 0..y, S, "in")?;
            lay.belt_line(
                data,
                &t.belt,
                &(x..4).map(|x| (x, y)).collect::<Vec<_>>(),
                E,
                "in",
            )?;
            lay.place(data, &t.inserter, 4, y, W, "")?;
        }
        lay.ports.push(Port::new(
            "in",
            pack,
            vec![pack.clone()],
            x,
            0,
            S,
            spec.rates[pack],
        ));
    }
    let cols = spec.labs.min(10);
    let mut poles = vec![(4, 1), (4, 5), (8, 1)];
    for k in 0..spec.labs {
        let (row, col) = (k / cols, k % cols);
        let (x, y) = (5 + 4 * col, 2 + 4 * row);
        lay.place(data, "lab", x, y, N, "")?;
        if row > 0 {
            lay.place(data, &spec.chain_inserter, x + 1, y - 1, N, "")?;
            poles.push((x - 1, y - 1));
        } else if col > 0 {
            lay.place(data, &spec.chain_inserter, x - 1, y + 1, W, "")?;
            poles.push((x - 1, y));
        }
    }
    for (x, y) in poles {
        if !lay.occupied((x, y)) {
            lay.place(data, &t.pole, x, y, N, "power")?;
        }
    }
    lay.info = json!({"kind":"lab_chain","labs":spec.labs,"packs":spec.packs})
        .as_object()
        .unwrap()
        .clone();
    Ok(lay)
}

#[derive(Serialize, Deserialize)]
pub struct Steam {
    pub boilers: i64,
    pub fuel: String,
    #[serde(flatten)]
    pub tiers: Tiers,
}

pub fn steam_source(spec: Steam, data: &GameData) -> Result<Layout> {
    use super::fluids::{fluid_role, PIPE};
    let boiler_flow = data.power.steam_per_boiler();
    if !(1..=20).contains(&spec.boilers) || spec.boilers as f64 * boiler_flow > data.power.offshore_pump.water_per_s {
        return Err(Error::Value("独立蒸汽源超过单个抽水泵的供水能力".into()));
    }
    let fuel_energy = data.fuel_values.get(&spec.fuel).copied().filter(|&energy| energy > 0.0)
        .ok_or_else(|| Error::Value(format!("无效锅炉燃料 {}", spec.fuel)))?;
    let mut layout = Layout::default();
    let steam = fluid_role("steam");
    let water = fluid_role("water");
    let last = 2 + (spec.boilers - 1) * 4;
    for x in 1..=last + 1 {
        layout.place(data, PIPE, x, 1, N, &steam)?;
    }
    for x in (2..=last).step_by(4) {
        layout.place(data, "boiler", x, 3, N, "process-steam")?;
        layout.place(data, PIPE, x+1, 2, N, &steam)?;
        layout.place(data, PIPE, x-1, 4, N, &water)?;
        layout.place(data, &spec.tiers.inserter, x+1, 5, S, "process-steam")?;
    }
    let belt = (2..=last+2).map(|x| (x,6)).collect::<Vec<_>>();
    layout.belt_line(data, &spec.tiers.belt, &belt, W, "fuel")?;
    let rate = spec.boilers as f64 * boiler_flow;
    let fuel = spec.boilers as f64 * data.power.boiler.consumption_w / fuel_energy;
    layout.ports = vec![
        Port::new("in", "water", vec!["water".into()], 1,4,E,rate).external(),
        Port::new("in", "fuel", vec![spec.fuel], last+2,6,W,fuel).external(),
        Port::new("out", "steam", vec!["steam".into()], 1,1,W,rate).external(),
    ];
    Ok(layout)
}

pub fn steam(spec: Steam, data: &GameData) -> Result<Layout> {
    let power = &data.power;
    if spec.boilers < 1
        || spec.boilers as f64 * power.steam_per_boiler() > power.offshore_pump.water_per_s
    {
        return Err(Error::Command("锅炉数量超过单个抽水泵的供水能力".into()));
    }
    let t = &spec.tiers;
    let mut lay = Layout::default();
    lay.name = "steam-power".into();
    lay.place(data, "offshore-pump", 0, 0, N, "")?;
    for y in 1..13 {
        lay.place(data, "pipe", 0, y, N, "")?;
    }
    lay.place(data, "pipe", 1, 12, N, "")?;
    let mut gap = vec![1];
    let mut x = 2;
    for i in 0..spec.boilers {
        lay.place(data, "boiler", x, 11, N, "")?;
        lay.place(data, "steam-engine", x, 6, N, "")?;
        lay.place(data, "steam-engine", x, 1, N, "")?;
        lay.place(data, &t.inserter, x + 1, 13, S, "")?;
        x += 3;
        if i % 2 == 1 && i + 1 < spec.boilers {
            lay.place(data, "pipe", x, 12, N, "")?;
            gap.push(x);
            x += 1;
        }
    }
    if spec.boilers % 2 == 0 {
        gap.push(x);
    }
    for x in gap {
        for y in [3, 8] {
            lay.place(data, &t.pole, x, y, N, "power")?;
        }
    }
    lay.belt_line(
        data,
        &t.belt,
        &(2..x).map(|x| (x, 14)).collect::<Vec<_>>(),
        W,
        "fuel",
    )?;
    let mw = spec.boilers as f64 * 2.0 * power.steam_engine.max_power_w / 1e6;
    let fuel = spec.boilers as f64 * power.boiler.consumption_w / data.fuel_values[&spec.fuel];
    lay.ports
        .push(Port::new("in", "fuel", vec![spec.fuel], x - 1, 14, W, fuel).external());
    lay.info = json!({"kind":"steam_power","boilers":spec.boilers,"max_mw":mw,"fuel_per_s":fuel})
        .as_object()
        .unwrap()
        .clone();
    Ok(lay)
}

#[derive(Serialize, Deserialize)]
pub struct Silo {
    pub items: Vec<String>,
    #[serde(default)]
    pub rates: IndexMap<String, f64>,
    pub recipe: String,
    #[serde(default)]
    pub auto_launch: bool,
    #[serde(default)]
    pub roboport: bool,
    #[serde(default)]
    pub modules: Vec<String>,
    #[serde(flatten)]
    pub tiers: Tiers,
}

/// Space Age rocket ingredients, or four inlet belts for vanilla satellite launches.
pub fn silo(spec: Silo, data: &GameData) -> Result<Layout> {
    if !(1..=4).contains(&spec.items.len()) {
        return Err(Error::Command("火箭发射井需要 1 至 4 种固体送料".into()));
    }
    let mut lay = Layout::default();
    lay.name = "rocket-silo".into();
    lay.place_with(data, "rocket-silo", 2, 2, N, "", |e| {
        e.recipe = Some(spec.recipe.clone());
        e.auto_launch = spec.auto_launch;
        if !spec.modules.is_empty() {
            e.modules = Some(spec.modules.clone());
        }
    })?;
    let cols: &[(i64, i64, i64, i64)] = if spec.items.len() <= 3 {
        &[(0, 1, 2, W), (6, 6, 1, N), (12, 11, 2, E)]
    } else {
        &[(0, 1, 2, W), (4, 4, 1, N), (8, 8, 1, N), (12, 11, 2, E)]
    };
    for (item, &(x, ix, iy, d)) in spec.items.iter().zip(cols) {
        let rows = if x == 0 || x == 12 { 3 } else { 1 };
        column(&mut lay, data, &spec.tiers.belt, x, 0..rows, S, "in")?;
        lay.place(data, &spec.tiers.inserter, ix, iy, d, "")?;
        lay.ports.push(Port::new("in", item, vec![item.clone()], x, 0, S, spec.rates.get(item).copied().unwrap_or(0.0)));
    }
    let poles: &[(i64, i64)] = if spec.items.len() <= 3 {
        &[(1, 3), (5, 1), (11, 3)]
    } else {
        &[(1, 3), (5, 1), (9, 1), (11, 3)]
    };
    for &(x, y) in poles {
        lay.place(data, &spec.tiers.pole, x, y, N, "power")?;
    }
    if spec.roboport {
        lay.place(data, "roboport", 4, 11, N, "logistics")?;
        lay.place(data, &spec.tiers.pole, 1, 9, N, "power")?;
        lay.place(data, &spec.tiers.pole, 3, 12, N, "power")?;
    }
    lay.info = json!({"kind":"rocket_silo","width":13,"auto_launch":spec.auto_launch})
        .as_object().unwrap().clone();
    Ok(lay)
}

#[cfg(test)]
mod space_template_tests {
    use super::*;

    #[test]
    fn legacy_depot_and_landing_params_rebuild_their_real_modules() {
        let data = crate::rules::gamedata::bundled_space_age();
        let depot = layout("depot", &json!({
            "items":["space-platform-starter-pack"],
            "rates":{"space-platform-starter-pack":0.001,"logistic-robot":0.003},
            "bars":{"space-platform-starter-pack":1},
            "limits":{"space-platform-starter-pack":1},
            "robots":10,
            "belt":"transport-belt","inserter":"inserter","pole":"small-electric-pole",
            "_recipes":["space-platform-starter-pack"]
        }), &data).unwrap();
        assert_eq!(depot.ports.len(), 2);
        assert!(depot.ports.iter().all(|p| p.kind == "in"));
        assert!(depot.entities.iter().any(|e| e.name == "passive-provider-chest" && e.bar == Some(1)));
        assert!(depot.entities.iter().any(|e| e.name == "roboport"));
        assert_eq!(depot.entities.iter().filter(|e| e.gate.is_some()).count(), 2);
        for port in &depot.ports {
            let intake = depot.entities.iter()
                .find(|e| e.name == "inserter" && (e.x, e.y) == (port.x, port.y + 2)).unwrap();
            assert_eq!(intake.filter.as_deref(), Some(port.items[0].as_str()));
        }

        let pad = layout("landing", &json!({
            "item":"space-science-pack","rate":0.3,"belt":"transport-belt",
            "inserter":"inserter","pole":"small-electric-pole"
        }), &data).unwrap();
        assert_eq!(pad.entities.iter().filter(|e| e.name == "cargo-landing-pad").count(), 1);
        assert_eq!(pad.ports.len(), 1);
        assert_eq!(pad.ports[0].kind, "out");
        assert_eq!(pad.ports[0].items, ["space-science-pack"]);
    }

    #[test]
    fn rocket_silo_has_unambiguous_inlets_and_no_belt_outlet() {
        let data = crate::rules::gamedata::bundled_space_age();
        for n in 1..=4 {
            let items = ["rocket-fuel", "processing-unit", "low-density-structure", "satellite"];
            let lay = silo(Silo {
                items: items[..n].iter().map(|s| (*s).into()).collect(),
                rates: IndexMap::from([("rocket-fuel".into(), 0.05)]),
                recipe: "rocket-part".into(),
                auto_launch: n == 4,
                roboport: false,
                modules: vec![],
                tiers: Tiers::default(),
            }, &data).unwrap();
            assert_eq!(lay.ports.len(), n);
            assert_eq!(lay.ports[0].rate, 0.05);
            assert!(lay.ports.iter().all(|p| p.kind == "in" && !p.external && p.y == 0));
            let mut occupied = std::collections::HashSet::new();
            assert!(lay.entities.iter().flat_map(|e| e.tiles()).all(|t| occupied.insert(t)));
            let target = lay.entities.iter().find(|e| e.name == "rocket-silo").unwrap();
            assert_eq!(target.recipe.as_deref(), Some("rocket-part"));
            assert_eq!(target.auto_launch, n == 4);
            assert_eq!(target.to_spec()["al"] == true, n == 4);
        }
        let with_port = silo(Silo {
            items: vec!["low-density-structure".into(), "processing-unit".into(), "rocket-fuel".into()],
            rates: IndexMap::from([("rocket-fuel".into(), 0.25)]),
            recipe: "rocket-part".into(),
            auto_launch: false,
            roboport: true,
            modules: vec![],
            tiers: Tiers::default(),
        }, &data).unwrap();
        assert!(with_port.collisions().is_empty());
        assert_eq!(with_port.entities.iter().map(|e| e.x + e.w).max().unwrap(), 13);
        let port = with_port.entities.iter().find(|e| e.name == "roboport").expect("local silo roboport");
        let target = with_port.entities.iter().find(|e| e.name == "rocket-silo").unwrap();
        let (px, py) = port.center();
        let (sx, sy) = target.center();
        assert!((px - sx).abs() <= 25.0 && (py - sy).abs() <= 25.0);
    }

    #[test]
    fn aquilo_stage15_16_heated_templates_keep_bus_ports_at_y0() {
        let data = crate::rules::gamedata::bundled_space_age();
        let cases: Vec<(&str, &str, Json)> = vec![
            ("smelting-lithium-plate-2", "smelting", json!({
                "product": "lithium-plate", "furnaces": 2, "furnace": "electric-furnace",
                "fuel": "coal", "modules": [], "beacons": false, "beacon_modules": [],
                "bus_inputs": true, "belt": "express-transport-belt",
                "inserter": "fast-inserter", "pole": "small-electric-pole", "aquilo_heat": true
            })),
            ("smelting-lithium-plate-3", "smelting", json!({
                "product": "lithium-plate", "furnaces": 3, "furnace": "electric-furnace",
                "fuel": "coal", "modules": [], "beacons": false, "beacon_modules": [],
                "bus_inputs": true, "belt": "express-transport-belt",
                "inserter": "fast-inserter", "pole": "small-electric-pole", "aquilo_heat": true
            })),
            ("smelting-lithium-plate-4", "smelting", json!({
                "product": "lithium-plate", "furnaces": 4, "furnace": "electric-furnace",
                "fuel": "coal", "modules": [], "beacons": false, "beacon_modules": [],
                "bus_inputs": true, "belt": "express-transport-belt",
                "inserter": "fast-inserter", "pole": "small-electric-pole", "aquilo_heat": true
            })),
            ("module-cryogenic-plant", "module", json!({
                "product": "cryogenic-plant", "rate": 0.02,
                "stages": [{"west": "cryogenic-plant", "east": null, "n_west": 1, "n_east": 0}],
                "x_items": ["refined-concrete", "superconductor"],
                "y_items": ["lithium-plate", "processing-unit"],
                "x_rates": {"refined-concrete": 0.4, "superconductor": 0.4},
                "y_rates": {"lithium-plate": 0.4, "processing-unit": 0.4},
                "assembler": "assembling-machine-3",
                "long_inserter": "long-handed-inserter", "out_inserter": "fast-inserter",
                "modules": {}, "beacons": false, "beacon_modules": [],
                "belt": "express-transport-belt", "inserter": "fast-inserter",
                "pole": "small-electric-pole", "aquilo_heat": true
            })),
            ("module-cryogenic-plant-yellow", "module", json!({
                "product": "cryogenic-plant", "rate": 0.02,
                "stages": [{"west": "cryogenic-plant", "east": null, "n_west": 1, "n_east": 0}],
                "x_items": ["processing-unit", "superconductor"],
                "y_items": ["lithium-plate", "refined-concrete"],
                "x_rates": {"processing-unit": 0.4, "superconductor": 0.4},
                "y_rates": {"lithium-plate": 0.4, "refined-concrete": 0.4},
                "assembler": "assembling-machine-3",
                "long_inserter": "long-handed-inserter", "out_inserter": "fast-inserter",
                "modules": {}, "beacons": false, "beacon_modules": [],
                "belt": "transport-belt", "inserter": "fast-inserter",
                "pole": "small-electric-pole", "aquilo_heat": true
            })),
            ("module-cryogenic-plant-2x2-yellow", "module", json!({
                "product": "cryogenic-plant", "rate": 0.08,
                "stages": [{"west": "cryogenic-plant", "east": null, "n_west": 2, "n_east": 2}],
                "x_items": ["processing-unit", "superconductor"],
                "y_items": ["lithium-plate", "refined-concrete"],
                "x_rates": {"processing-unit": 0.8, "superconductor": 0.8},
                "y_rates": {"lithium-plate": 0.8, "refined-concrete": 0.8},
                "assembler": "assembling-machine-3",
                "long_inserter": "long-handed-inserter", "out_inserter": "fast-inserter",
                "modules": {}, "beacons": false, "beacon_modules": [],
                "belt": "transport-belt", "inserter": "fast-inserter",
                "pole": "small-electric-pole", "aquilo_heat": true
            })),
            ("silo-rocket-part", "silo", json!({
                "items": ["processing-unit", "low-density-structure", "rocket-fuel"],
                "rates": {"processing-unit": 0.05, "low-density-structure": 0.05, "rocket-fuel": 0.05},
                "recipe": "rocket-part", "auto_launch": false, "modules": [],
                "belt": "express-transport-belt", "inserter": "fast-inserter",
                "pole": "small-electric-pole", "aquilo_heat": true
            })),
            ("sa_cryo-fluoroketone", "sa_cryo", json!({
                "recipe": "fluoroketone", "machines": 1, "rate": 5.0, "target": null,
                "belt": "express-transport-belt", "inserter": "fast-inserter",
                "long_inserter": "long-handed-inserter", "pole": "small-electric-pole",
                "inserter_stack": 1, "modules": [], "beacons": false, "beacon_modules": [],
                "egg_burner": false, "aquilo_heat": true
            })),
            ("sa_cryo-fluoroketone-cooling", "sa_cryo", json!({
                "recipe": "fluoroketone-cooling", "machines": 1, "rate": 5.0, "target": null,
                "belt": "express-transport-belt", "inserter": "fast-inserter",
                "long_inserter": "long-handed-inserter", "pole": "small-electric-pole",
                "inserter_stack": 1, "modules": [], "beacons": false, "beacon_modules": [],
                "egg_burner": false, "aquilo_heat": true
            })),
            ("sa_cryo-cryogenic-science-pack", "sa_cryo", json!({
                "recipe": "cryogenic-science-pack", "machines": 2, "rate": 0.5, "target": null,
                "belt": "express-transport-belt", "inserter": "fast-inserter",
                "long_inserter": "long-handed-inserter", "pole": "small-electric-pole",
                "inserter_stack": 1, "modules": [], "beacons": false, "beacon_modules": [],
                "egg_burner": false, "aquilo_heat": true
            })),
            ("sa_chem_fluid-ice-melting", "sa_chem_fluid", json!({
                "recipe": "ice-melting", "machines": 1, "rate": 20.0, "target": null,
                "belt": "express-transport-belt", "inserter": "fast-inserter",
                "long_inserter": "long-handed-inserter", "pole": "small-electric-pole",
                "inserter_stack": 1, "modules": [], "beacons": false, "beacon_modules": [],
                "egg_burner": false, "aquilo_heat": true
            })),
            ("raw_lane-aquilo", "raw_lane", json!({
                "item": "holmium-plate", "rate": 0.5,
                "belt": "express-transport-belt", "pole": "small-electric-pole",
                "aquilo_heat": true
            })),
            ("export_depot-cryo", "export_depot", json!({
                "items": ["cryogenic-science-pack"],
                "limits": {"cryogenic-science-pack": 2000},
                "belt": "express-transport-belt", "inserter": "fast-inserter",
                "pole": "small-electric-pole", "chest": "passive-provider-chest",
                "meters": true, "aquilo_heat": true
            })),
            ("byproduct_buffer-ice-recycler-void", "byproduct_buffer", json!({
                "item": "ice", "rate": 4.0,
                "belt": "transport-belt", "inserter": "fast-inserter",
                "pole": "small-electric-pole", "recycler_void": true,
                "aquilo_heat": true
            })),
            ("byproduct_buffer-ice-chests", "byproduct_buffer", json!({
                "item": "ice", "rate": 4.0,
                "belt": "transport-belt", "inserter": "fast-inserter",
                "pole": "small-electric-pole", "chest": "steel-chest", "chests": 6,
                "aquilo_heat": true
            })),
        ];
        let mut failures = Vec::new();
        for (label, kind, spec) in cases {
            match layout(kind, &spec, &data) {
                Err(e) => failures.push(format!("{label}: build err {e}")),
                Ok(lay) => {
                    let norm = crate::geometry::bus_layout::normalize(&lay);
                    let bad_ports: Vec<_> = norm
                        .ports
                        .iter()
                        .filter(|p| !p.external && p.y != 0)
                        .map(|p| format!("{}@({},{})", p.name, p.x, p.y))
                        .collect();
                    let unheated = lay.info.get("unheated").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
                    let hcomps = lay.info.get("heat_components").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
                    let colls = lay.collisions().len();
                    let pow_ok = super::super::base::check_power(&lay, &data, &[]).ok();
                    let blocked_out: Vec<_> = lay
                        .ports
                        .iter()
                        .filter(|p| lay.occupied(p.outside()))
                        .map(|p| p.name.clone())
                        .collect();
                    if !bad_ports.is_empty() || unheated > 0 || hcomps > 1 || colls > 0 || !pow_ok || !blocked_out.is_empty() {
                        failures.push(format!(
                            "{label}: raw_bbox={:?} bad_ports={bad_ports:?} unheated={unheated} hcomps={hcomps} colls={colls} pow_ok={pow_ok} blocked_out={blocked_out:?}",
                            lay.bbox()
                        ));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "Aquilo heated template failures:\n{}", failures.join("\n"));
    }
}

/// Shift a bus-facing layout 4 tiles south and bridge every north bus port (`y == 0`)
/// through an underground-belt pair at `y=1 <-> y=3`, leaving row `y=2` completely open
/// across the full module width so `add_heat_pipes` never spills north of `y=0`.
fn open_aquilo_north_corridor(lay: &Layout, belt: &str, data: &GameData) -> Result<Layout> {
    let ug = data.underground_for(belt)?;
    let mut out = lay.moved(0, 4);
    let bus_ports: Vec<(usize, i64, bool)> = out
        .ports
        .iter()
        .enumerate()
        .filter(|(_, p)| !p.external && p.y == 4 && matches!(p.kind.as_str(), "in" | "out"))
        .map(|(i, p)| (i, p.x, p.kind == "in"))
        .collect();
    for (idx, px, is_in) in bus_ports {
        if is_in {
            out.place(data, belt, px, 0, S, "in")?;
            out.place_with(data, &ug, px, 1, S, "in", |e| e.ug = Some("input".into()))?;
            out.place_with(data, &ug, px, 3, S, "in", |e| e.ug = Some("output".into()))?;
        } else {
            out.place_with(data, &ug, px, 3, N, "out", |e| e.ug = Some("input".into()))?;
            out.place_with(data, &ug, px, 1, N, "out", |e| e.ug = Some("output".into()))?;
            out.place(data, belt, px, 0, N, "out")?;
        }
        out.ports[idx].y = 0;
    }
    Ok(out)
}

pub fn layout(kind: &str, spec: &Json, data: &GameData) -> Result<Layout> {
    match kind {
        "smelting" | "steel" => {
            let aquilo_heat = spec.get("aquilo_heat") == Some(&json!(true));
            let lay = smelting_ex(serde_json::from_value(spec.clone())?, data, aquilo_heat)?;
            if aquilo_heat {
                super::sa_machines::add_heat_pipes(&lay, data)
            } else {
                Ok(lay)
            }
        }
        "silo" => {
            let parsed: Silo = serde_json::from_value(spec.clone())?;
            let belt = parsed.tiers.belt.clone();
            let lay = silo(parsed, data)?;
            if spec.get("aquilo_heat") == Some(&json!(true)) {
                let lay = open_aquilo_north_corridor(&lay, &belt, data)?;
                super::sa_machines::add_heat_pipes(&lay, data)
            } else {
                Ok(lay)
            }
        }
        "chemical_cell" => {
            let cell = serde_json::from_value(spec.clone())?;
            let aquilo_heat = spec.get("aquilo_heat") == Some(&json!(true));
            let fluid_gate: Option<super::chemical::FluidGate> = spec.get("fluid_gate")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()?;
            let modules: Vec<String> = match spec.get("beacon_modules") {
                Some(beacon) if !beacon.is_null() => serde_json::from_value(beacon.clone())?,
                _ => Vec::new(),
            };
            super::chemical::build_with_options(&cell, data, &modules, aquilo_heat, fluid_gate.as_ref())
        }
        "depot" => super::platform::build_depot(&serde_json::from_value(spec.clone())?, data),
        "export_depot" => super::platform::build_export_depot(&serde_json::from_value(spec.clone())?, data),
        "landing" => super::landing::build_landing(&serde_json::from_value(spec.clone())?, data),
        "module" => chain(serde_json::from_value(spec.clone())?, data),
        "lab_chain" => labs(serde_json::from_value(spec.clone())?, data),
        "sa_biolab" => super::biolab::build(&serde_json::from_value(spec.clone())?, data),
        "sa_scrap_recycler" => super::planetary::recycler(&serde_json::from_value(spec.clone())?, data),
        "sa_ag_farm" => super::planetary::farm(&serde_json::from_value(spec.clone())?, data),
        "sa_bacteria_ore" => super::planetary::bacteria_ore(&serde_json::from_value(spec.clone())?, data),
        "sa_captive_spawner" => super::planetary::captive(&serde_json::from_value(spec.clone())?, data),
        "power" => steam(serde_json::from_value(spec.clone())?, data),
        "steam_source" => steam_source(serde_json::from_value(spec.clone())?, data),
        "nuclear" => super::nuclear::build(&serde_json::from_value(spec.clone())?, data),
        "uranium" => super::nuclear::uranium(&serde_json::from_value(spec.clone())?, data),
        "kovarex" => super::nuclear::kovarex(&serde_json::from_value(spec.clone())?, data),
        "solar" => super::solar::build_solar(&serde_json::from_value(spec.clone())?, data),
        "rail_inlet" | "raw_lane" | "rail_tank" | "bus_export" | "byproduct_buffer" => {
            let parsed: RailReceiver = serde_json::from_value(spec.clone())?;
            let belt = parsed.belt.clone();
            let recycler_void = parsed.recycler_void;
            let lay = rail_receiver(kind, &parsed, data)?;
            if spec.get("aquilo_heat") == Some(&json!(true)) {
                let lay = if kind == "byproduct_buffer" && !recycler_void {
                    open_aquilo_north_corridor(&lay, &belt, data)?
                } else {
                    lay
                };
                super::sa_machines::add_heat_pipes(&lay, data)
            } else {
                Ok(lay)
            }
        }
        "vulcanus_acid_power" | "heating_tower_power" | "fulgora_lightning_power" | "fusion_power" =>
            super::sa_power::build(kind, &serde_json::from_value(spec.clone())?, data),
        "sa_foundry" => {
            super::sa_machines::build_foundry_row(&serde_json::from_value(spec.clone())?, data)
        }
        "sa_emp" => super::sa_machines::build_emp_row(&serde_json::from_value(spec.clone())?, data),
        "sa_biochamber" => {
            super::sa_machines::build_biochamber_row(&serde_json::from_value(spec.clone())?, data)
        }
        "sa_cryo" => {
            super::sa_machines::build_cryogenic_row(&serde_json::from_value(spec.clone())?, data)
        }
        "sa_chem_fluid" => {
            super::sa_machines::build_chem_fluid_row(&serde_json::from_value(spec.clone())?, data)
        }
        _ => Err(Error::Command(format!("暂不支持施工模板：{kind}"))),
    }
}

#[derive(Deserialize)]
struct RailReceiver {
    item: String,
    rate: f64,
    belt: String,
    pole: String,
    #[serde(default)]
    inserter: Option<String>,
    #[serde(default)]
    chest: Option<String>,
    #[serde(default)]
    chests: Option<i64>,
    #[serde(default)]
    recycler_void: bool,
    #[serde(default)]
    aquilo_heat: bool,
}

fn rail_receiver(kind: &str, spec: &RailReceiver, data: &GameData) -> Result<Layout> {
    let item = || vec![spec.item.clone()];
    let mut layout = Layout::default();
    if kind == "rail_tank" {
        use super::fluids::{fluid_role, PIPE, TANK};
        let role = fluid_role(&spec.item);
        layout.name = format!("fluid_tank:{}", spec.item);
        layout.place(data, TANK, 0, 0, N, &role)?;
        layout.place(data, PIPE, 2, 3, N, &role)?;
        layout.place(data, &spec.pole, 3, 0, N, "power")?;
        layout.ports.push(Port::new("in", "in", item(), 2, 3, N, spec.rate).external());
    } else if kind == "bus_export" {
        layout.name = format!("export:{}", spec.item);
        layout.belt_line(data, &spec.belt, &[(0, 0), (0, 1), (0, 2), (0, 3)], S, "export")?;
        layout.place(data, &spec.pole, 1, 1, N, "power")?;
        layout.ports.push(Port::new("in", "in", item(), 0, 0, S, spec.rate));
        layout.ports.push(Port::new("out", "out", item(), 0, 3, S, spec.rate).external());
    } else if kind == "byproduct_buffer" && spec.recycler_void {
        let inserter = spec.inserter.as_deref().unwrap_or("fast-inserter");
        let ug = data.underground_for(&spec.belt)?;
        layout.name = format!("void:{}", spec.item);
        // Bus input at (0,0) -> underground bridge (0,1)..(0,3) leaves y=2 open across
        // the module so Aquilo heat-pipes connect without spilling north of y=0.
        layout.place(data, &spec.belt, 0, 0, S, "buffer")?;
        layout.place_with(data, &ug, 0, 1, S, "buffer", |e| e.ug = Some("input".into()))?;
        layout.place_with(data, &ug, 0, 3, S, "buffer", |e| e.ug = Some("output".into()))?;
        layout.belt_line(data, &spec.belt, &[(0, 4), (0, 5)], S, "buffer")?;
        layout.place(data, inserter, 1, 4, W, "buffer")?;
        layout.place(data, inserter, 1, 5, W, "buffer")?;
        // Two 2x4 recyclers nose-to-nose: south recycler drops directly into north recycler,
        // north recycler drops directly back into south recycler, voiding 75% per 0.0625s pass.
        layout.place(data, "recycler", 2, 4, S, "void-recycler")?;
        layout.place(data, "recycler", 2, 8, N, "void-recycler")?;
        layout.place(data, &spec.pole, 1, 0, N, "power")?;
        // Keep (0,6) and (1,6) open so Aquilo heat-pipes connect to inserter (1,5), while
        // pole (0,7) stays within 7.5-tile small-electric-pole wire reach of (1,0).
        layout.place(data, &spec.pole, 0, 7, N, "power")?;
        super::sa_machines::ensure_connected_power(&mut layout, data, &spec.pole)?;
        layout.ports.push(Port::new("in", "in", item(), 0, 0, S, spec.rate));
    } else if kind == "byproduct_buffer" {
        let inserter = spec.inserter.as_deref().unwrap_or("fast-inserter");
        let chest = spec.chest.as_deref().unwrap_or("steel-chest");
        let chests = spec.chests.unwrap_or(8).clamp(2, 12);
        let pitch = if spec.aquilo_heat { 2 } else { 1 };
        let span = chests * pitch;
        layout.name = format!("buffer:{}", spec.item);
        let belt_tiles: Vec<_> = (0..span).map(|y| (0, y)).collect();
        layout.belt_line(data, &spec.belt, &belt_tiles, S, "buffer")?;
        for i in 0..chests {
            let y = i * pitch;
            layout.place(data, inserter, 1, y, W, "buffer")?;
            layout.place(data, chest, 2, y, N, "buffer")?;
        }
        layout.place(data, &spec.pole, 3, 1, N, "power")?;
        if span > 4 {
            layout.place(data, &spec.pole, 3, span - 2, N, "power")?;
        }
        if spec.aquilo_heat {
            super::sa_machines::ensure_connected_power(&mut layout, data, &spec.pole)?;
        }
        layout.ports.push(Port::new("in", "in", item(), 0, 0, S, spec.rate));
    } else {
        layout.name = format!("raw:{}", spec.item);
        layout.belt_line(data, &spec.belt, &[(0, 3), (0, 2), (0, 1), (0, 0)], N, "feed")?;
        layout.place(data, &spec.pole, 1, 1, N, "power")?;
        layout.ports.push(Port::new("in", "in", item(), 0, 3, N, spec.rate).external());
        layout.ports.push(Port::new("out", "out", item(), 0, 0, N, spec.rate));
        let capacity = data.belts[&spec.belt].items_per_s;
        if spec.rate > capacity + 1e-9 {
            layout.warnings.push(format!("{} 需要 {}/s，超过一条 {}（{capacity}/s）",
                spec.item, spec.rate, spec.belt));
        }
    }
    Ok(layout)
}

#[cfg(test)]
mod shared_inlet_tests {
    use super::*;
    use std::collections::HashSet;

    fn spec(furnace: &str, furnaces: i64, shared: bool) -> Smelting {
        Smelting {
            product: "iron-plate".into(),
            furnaces,
            furnace: furnace.into(),
            fuel: "coal".into(),
            modules: vec![],
            beacons: false,
            beacon_modules: vec![],
            bus_inputs: false,
            shared_inlet: shared,
            one_side: false,
            tiers: Tiers::default(),
        }
    }

    fn inlets(lay: &Layout) -> Vec<&Port> {
        lay.ports.iter().filter(|p| p.kind == "in").collect()
    }

    #[test]
    fn one_inlet_feeds_both_furnace_columns_through_a_splitter() {
        let data = crate::rules::gamedata::bundled_space_age();
        let two = smelting(spec("stone-furnace", 6, false), &data).unwrap();
        let one = smelting(spec("stone-furnace", 6, true), &data).unwrap();
        let (a, b) = (inlets(&two)[0].clone(), inlets(&two)[1].clone());
        let ins = inlets(&one);
        assert_eq!(ins.len(), 1, "{:?}", one.ports);
        let port = ins[0];
        assert!(port.external);
        assert_eq!(port.items, vec!["iron-ore".to_string(), "coal".to_string()]);
        assert!((port.rate - (a.rate + b.rate)).abs() < 1e-9);
        assert!((port.split["coal"] - (a.split["coal"] + b.split["coal"])).abs() < 1e-9);
        assert_eq!((port.x, port.y, port.d), ((a.x + b.x) / 2, a.y + 4, N));
        let mut seen = HashSet::new();
        for e in &one.entities {
            for t in e.tiles() {
                assert!(seen.insert(t), "two entities on {t:?}");
            }
        }
        let at = |x: i64, y: i64| one.entities.iter().find(|e| e.tiles().any(|t| t == (x, y))).map(|e| (e.name.as_str(), e.d));
        let splitters: Vec<_> = one.entities.iter().filter(|e| e.name == "splitter").collect();
        assert_eq!(splitters.len(), 1);
        assert_eq!((splitters[0].x, splitters[0].y, splitters[0].d), (port.x, port.y - 1, N));
        let row = a.y + 2;
        assert_eq!(at(port.x, row), Some(("transport-belt", W)));
        assert_eq!(at(port.x + 1, row), Some(("transport-belt", E)));
        for x in [a.x, b.x] {
            for y in a.y..=row {
                assert_eq!(at(x, y), Some(("transport-belt", N)), "inlet column {x} row {y}");
            }
        }
        for x in a.x + 1..b.x {
            let want = if x <= port.x { W } else { E };
            assert_eq!(at(x, row), Some(("transport-belt", want)), "manifold {x}");
        }
    }

    #[test]
    fn a_belt_too_slow_for_the_whole_module_keeps_two_inlets() {
        let data = crate::rules::gamedata::bundled_space_age();
        let big = smelting(spec("electric-furnace", 30, true), &data).unwrap();
        assert_eq!(inlets(&big).len(), 2);
        let one_side = smelting(spec("stone-furnace", 1, true), &data).unwrap();
        assert_eq!(inlets(&one_side).len(), 1);
        assert_eq!(inlets(&one_side)[0].name, "in_a");
    }

    #[test]
    fn one_sided_electric_module_fits_the_slot_of_a_two_column_steel_module() {
        let data = crate::rules::gamedata::bundled_space_age();
        let steel = smelting(spec("steel-furnace", 5, true), &data).unwrap();
        let mut one = spec("electric-furnace", 5, false);
        one.one_side = true;
        let electric = smelting(one, &data).unwrap();
        let width = |lay: &Layout| lay.entities.iter().map(|e| e.x + e.w).max().unwrap() - lay.entities.iter().map(|e| e.x).min().unwrap();
        assert!(width(&electric) <= width(&steel), "{} > {}", width(&electric), width(&steel));
        assert_eq!(electric.entities.iter().filter(|e| e.name == "electric-furnace").count(), 5);
        let ins = inlets(&electric);
        assert_eq!(ins.len(), 1);
        assert_eq!(ins[0].items, vec!["iron-ore".to_string()]);
        assert!(ins[0].external);
    }

    #[test]
    fn shared_inlet_coexists_with_aquilo_heated_rows() {
        let data = crate::rules::gamedata::bundled_space_age();
        let cooled = smelting_ex(spec("electric-furnace", 2, true), &data, false).unwrap();
        let cooled_ins = inlets(&cooled);
        assert_eq!(cooled_ins.len(), 1, "{:?}", cooled.ports);
        assert_eq!(cooled_ins[0].name, "in");
        assert!(cooled_ins[0].external);
        assert_eq!(cooled.entities.iter().filter(|e| e.name == "splitter").count(), 1);

        let heated = smelting_ex(spec("electric-furnace", 2, true), &data, true).unwrap();
        let heated_ins = inlets(&heated);
        assert_eq!(heated_ins.len(), 2, "{:?}", heated.ports);
        assert_eq!(
            heated_ins.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            vec!["in_a", "in_b"]
        );
        assert!(heated_ins.iter().all(|p| p.external));
        assert!(heated.entities.iter().all(|e| e.name != "splitter"));
        let out = heated.ports.iter().find(|p| p.kind == "out").unwrap();
        let out_entities: Vec<_> = heated
            .entities
            .iter()
            .filter(|e| e.role == "out" && e.x == out.x)
            .collect();
        assert!(out_entities.iter().any(|e| e.name == "underground-belt" && e.is_ug_input()));
        assert!(out_entities.iter().any(|e| e.name == "underground-belt" && e.is_ug_output()));
        let with_pipes = super::super::sa_machines::add_heat_pipes(&heated, &data).unwrap();
        assert!(with_pipes.entities.iter().any(|e| e.name == "heat-pipe"));
    }
}
