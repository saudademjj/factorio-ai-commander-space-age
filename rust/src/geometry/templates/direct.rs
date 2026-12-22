//! Assemblers that hand an intermediate straight to the machines consuming it.
//!
//! One unit stacks a feeder, a gap row with up to two inserters around a pole, and a
//! consumer. A slow consumer shares its feeder with a second one on the other side:
//!
//! ```text
//! ^ FFF<v      out belt | feeder   | raw input arm | shared input belt
//! ^ ipi        gap row: inserter, pole, inserter
//! ^<CCC<v      output arm | consumer | input arm
//! ```
//!
//! Units alternate between a west and an east column around the input belts.
use super::base::{Layout, Port, E, N, S, W};
use super::production::Tiers;
use crate::core::{Error, Json, Result};
use crate::geometry::solver::Step;
use crate::rules::GameData;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::json;

const LONG: &str = "long-handed-inserter";
/// The pole in a gap row reaches two rows into the machines above and below it.
const SLOTS: i64 = 2;
/// Five units per column keep a module within the depth of a 24-machine array.
pub const MAX_UNITS: i64 = 10;

#[derive(Clone, Serialize, Deserialize)]
pub struct Direct {
    pub product: String,
    pub rate: f64,
    pub recipe: String,
    pub feeder: String,
    /// Consumer machines, and how many of them share one feeder (1 or 2).
    pub machines: i64,
    pub per_feeder: i64,
    pub link_arms: i64,
    pub feeder_arms: i64,
    pub x_arms: i64,
    pub y_arms: i64,
    pub out_arms: i64,
    /// Items on the belt next to the west column, then on the one next to the east column.
    pub x_items: Vec<String>,
    pub y_items: Vec<String>,
    pub rates: IndexMap<String, f64>,
    pub assembler: String,
    #[serde(flatten)]
    pub tiers: Tiers,
}

impl Direct {
    pub fn feeders(&self) -> i64 {
        units(self.machines, self.per_feeder)
    }

    /// Rows above the first machine: belt merges, and arms that must sit below them.
    fn head(&self) -> i64 {
        let merged = if !self.y_items.is_empty() {
            3
        } else if self.x_items.len() == 2 {
            2
        } else {
            0
        };
        let arms = if self.per_feeder == 2 && self.machines > 1 {
            self.x_arms + self.y_arms
        } else {
            self.feeder_arms
        };
        (merged + arms - 3).max(1)
    }

    /// Consumers of each unit in one column (0 = west, 1 = east).
    fn column(&self, side: i64) -> Vec<i64> {
        (0..self.feeders())
            .filter(|unit| unit % 2 == side)
            .map(|unit| (self.machines - unit * self.per_feeder).min(self.per_feeder))
            .collect()
    }

    pub fn depth(&self) -> i64 {
        let rows = |side| self.column(side).iter().map(|&n| 3 + 4 * n).sum::<i64>();
        self.head() + rows(0).max(rows(1)) + i64::from(self.feeders() > 1)
    }

    /// Size a direct module for `consumer`, whose `item` comes from `feeder` alone.
    /// `None` when the recipe, the arms or the belts cannot carry the flow.
    pub fn fit(
        consumer: &Step,
        feeder: &Step,
        item: &str,
        product: &str,
        tiers: &Tiers,
        data: &GameData,
    ) -> Option<Self> {
        let made = data.recipes.get(&feeder.recipe)?;
        let used = data.recipes.get(&consumer.recipe)?;
        let [raw] = made.ingredients.as_slice() else { return None };
        if made.products.len() != 1
            || used.products.len() != 1
            || raw.kind != "item"
            || used.ingredients.iter().chain(&used.products).any(|a| a.kind != "item")
            || consumer.crafts_per_s <= 0.0
            || consumer.machines_exact <= 0.0
            || feeder.machines_exact <= 0.0
        {
            return None;
        }
        let mut items: Vec<String> = vec![raw.name.clone()];
        items.extend(
            used.ingredients
                .iter()
                .map(|a| a.name.clone())
                .filter(|name| name != item && *name != raw.name),
        );
        let y_items = match items.len() {
            1 | 2 => vec![],
            3 => items.split_off(1),
            _ => return None,
        };
        let crafts = consumer.crafts_per_s;
        let load = |names: &[String]| -> f64 {
            names.iter().filter_map(|name| consumer.inputs.get(name)).sum::<f64>() / crafts
        };
        let need = consumer.inputs.get(item)? / crafts;
        let made_rate = *feeder.outputs.get(item)?;
        let raw_per_item = feeder.inputs.get(&raw.name)? / made_rate;
        let (x_load, y_load) = (load(&items), load(&y_items));
        let out_load = consumer.outputs.get(product)? / crafts;

        let near = data.inserter_of(&tiers.inserter)?.items_per_s(1);
        // Either column may have to reach over the other belt.
        let side = if y_items.is_empty() {
            near
        } else {
            near.min(data.inserter_of(LONG)?.items_per_s(1))
        };
        let slots = SLOTS as f64;
        let shared = x_load > 0.0 && y_load > 0.0;
        let input_slots = if shared { 1.0 } else { slots };
        let per_load = |capacity: f64, load: f64| if load > 0.0 { capacity / load } else { f64::INFINITY };
        let mut best: Option<Self> = None;
        for per_feeder in 1..=2 {
            let k = per_feeder as f64;
            let each = [
                crafts / consumer.machines_exact,
                per_load(slots * near, need),
                per_load(made_rate / feeder.machines_exact, need * k),
                per_load(slots * side, need * raw_per_item * k),
                per_load(input_slots * side, x_load),
                per_load(input_slots * side, y_load),
                per_load(slots * near, out_load),
            ]
            .into_iter()
            .fold(f64::INFINITY, f64::min);
            let machines = (crafts / each - 1e-9).ceil().max(1.0);
            if !machines.is_finite() || machines > 1e6 {
                continue;
            }
            let actual = crafts / machines;
            let arms = |flow: f64, capacity: f64| {
                if flow > 0.0 { ((flow / capacity - 1e-9).ceil() as i64).max(1) } else { 0 }
            };
            let mut rates: IndexMap<String, f64> = items
                .iter()
                .chain(&y_items)
                .map(|name| (name.clone(), consumer.inputs.get(name).copied().unwrap_or_default()))
                .collect();
            rates[&raw.name] += consumer.inputs[item] * raw_per_item;
            let next = Self {
                product: product.into(),
                rate: consumer.outputs[product],
                recipe: consumer.recipe.clone(),
                feeder: feeder.recipe.clone(),
                machines: machines as i64,
                per_feeder,
                link_arms: arms(actual * need, near),
                feeder_arms: arms(actual * need * raw_per_item * k, side),
                x_arms: arms(actual * x_load, side),
                y_arms: arms(actual * y_load, side),
                out_arms: arms(actual * out_load, near),
                x_items: items.clone(),
                y_items: y_items.clone(),
                rates,
                assembler: consumer.machine.clone(),
                tiers: tiers.clone(),
            };
            let size = |d: &Self| (d.depth(), d.machines + d.feeders());
            if best.as_ref().is_none_or(|b| size(&next) < size(b)) {
                best = Some(next);
            }
        }
        best
    }

    /// Split into equal modules that fit the depth limit and one belt lane per item.
    pub fn split(&self, data: &GameData) -> Option<Vec<Self>> {
        let belt = data.belts.get(&self.tiers.belt)?.items_per_s;
        let lane = belt / 2.0;
        let mut groups = (self.feeders() + MAX_UNITS - 1) / MAX_UNITS;
        // Output arms all drop on the far lane. Two items on one belt take a lane each.
        let mut require = |rate: f64, capacity: f64| {
            groups = groups.max((rate / capacity - 1e-9).ceil() as i64);
        };
        require(self.rate, lane);
        for items in [&self.x_items, &self.y_items] {
            for item in items.iter() {
                require(self.rates[item], if items.len() == 1 { belt } else { lane });
            }
        }
        if groups > self.machines {
            return None;
        }
        Some(
            (0..groups)
                .map(|i| {
                    let machines = self.machines / groups + i64::from(i < self.machines % groups);
                    let share = machines as f64 / self.machines as f64;
                    Self {
                        machines,
                        rate: self.rate * share,
                        rates: self.rates.iter().map(|(k, v)| (k.clone(), v * share)).collect(),
                        ..self.clone()
                    }
                })
                .collect(),
        )
    }
}

fn units(machines: i64, per_feeder: i64) -> i64 {
    (machines + per_feeder - 1) / per_feeder
}

struct Machine {
    row: i64,
    /// Rows for arms, nearest the pole first.
    slots: [i64; 2],
    east: bool,
    feeder: bool,
}

pub fn build(spec: Direct, data: &GameData) -> Result<Layout> {
    let has_y = !spec.y_items.is_empty();
    if !(1..=2).contains(&spec.per_feeder)
        || !(1..=MAX_UNITS).contains(&spec.feeders())
        || !(1..=2).contains(&spec.x_items.len())
        || (has_y && (spec.x_items.len(), spec.y_items.len()) != (1, 2))
        || [spec.feeder_arms, spec.x_arms + spec.y_arms, spec.link_arms, spec.out_arms]
            .iter()
            .any(|n| !(1..=SLOTS).contains(n))
    {
        return Err(Error::Command(format!("{} 不能直接递料", spec.product)));
    }
    let t = &spec.tiers;
    let head = spec.head();
    let two = spec.feeders() > 1;
    let (x, y) = (6, 7);
    // East column: input arm, machine, output arm, output belt.
    let ie = if has_y { 8 } else { 7 };
    let (me, ioe, oe) = (ie + 1, ie + 4, ie + 5);
    let mut lay = Layout { name: format!("assembler:{}", spec.product), ..Default::default() };

    let mut inlet = |name: &str, item: &str, tiles: &[(i64, i64, i64)]| -> Result<()> {
        for &(x, y, d) in tiles {
            lay.place(data, &t.belt, x, y, d, "feed")?;
        }
        lay.ports.push(Port::new("in", name, vec![item.into()], tiles[0].0, 0, S, spec.rates[item]));
        Ok(())
    };
    // First belt row of each shared column.
    let (x_top, y_top) = if has_y {
        inlet("x_west", &spec.x_items[0], &[(5, 0, S), (5, 1, S), (5, 2, E)])?;
        inlet("y_west", &spec.y_items[0], &[(6, 0, S), (6, 1, E)])?;
        inlet("y_east", &spec.y_items[1], &[(8, 0, S), (8, 1, W)])?;
        (2, 1)
    } else if spec.x_items.len() == 2 {
        inlet("x_west", &spec.x_items[0], &[(5, 0, S), (5, 1, E)])?;
        inlet("x_east", &spec.x_items[1], &[(7, 0, S), (7, 1, W)])?;
        (1, 0)
    } else {
        inlet("x_west", &spec.x_items[0], &[(x, 0, S)])?;
        (1, 0)
    };

    let mut machines = vec![];
    // Gap rows with the direction their inserters pick from.
    let mut gaps = vec![];
    let mut end = head;
    for side in [0, 1] {
        let east = side == 1;
        let mut row = head;
        for consumers in spec.column(side) {
            let mut put = |row: i64, gap: i64, feeder: bool| {
                let slots = if gap < row { [gap + 1, gap + 2] } else { [gap - 1, gap - 2] };
                machines.push(Machine { row, slots, east, feeder });
            };
            if consumers == 2 {
                put(row, row + 3, false);
                gaps.push((row + 3, S, east));
                row += 4;
            }
            put(row, row + 3, true);
            gaps.push((row + 3, N, east));
            put(row + 4, row + 3, false);
            row += 7;
        }
        end = end.max(row);
    }
    // Callers that ask what a module makes read its first recipe.
    machines.sort_by_key(|m| m.feeder);

    let (mut x_end, mut y_end, mut out_top, mut out_end) = (x_top, y_top, end, 0);
    for m in &machines {
        let (mx, inside, outside, pick) = if m.east { (me, ie, ioe, W) } else { (2, 5, 1, E) };
        let recipe = if m.feeder { &spec.feeder } else { &spec.recipe };
        lay.place_with(data, &spec.assembler, mx, m.row, N, "", |e| e.recipe = Some(recipe.clone()))?;
        let (x_arms, y_arms) = if m.feeder { (spec.feeder_arms, 0) } else { (spec.x_arms, spec.y_arms) };
        for (i, &row) in m.slots.iter().take((x_arms + y_arms) as usize).enumerate() {
            let from_x = (i as i64) < x_arms;
            // The belt next to this column is within reach of a plain inserter.
            let arm = if !has_y || from_x != m.east { t.inserter.as_str() } else { LONG };
            lay.place(data, arm, inside, row, pick, "")?;
            let last = if from_x { &mut x_end } else { &mut y_end };
            *last = row.max(*last);
        }
        if !m.feeder {
            for &row in m.slots.iter().take(spec.out_arms as usize) {
                lay.place(data, &t.inserter, outside, row, pick, "")?;
                if m.east {
                    out_top = out_top.min(row);
                } else {
                    out_end = out_end.max(row);
                }
            }
        }
    }
    for (row, pick, east) in gaps {
        let mx = if east { me } else { 2 };
        for dx in [0, 2].into_iter().take(spec.link_arms as usize) {
            lay.place(data, &t.inserter, mx + dx, row, pick, "direct")?;
        }
        lay.place(data, &t.pole, mx + 1, row, N, "power")?;
    }
    lay.place(data, &t.pole, 3, 0, N, "power")?;

    let column = |x: i64, rows: std::ops::RangeInclusive<i64>| rows.map(|y| (x, y)).collect::<Vec<_>>();
    lay.belt_line(data, &t.belt, &column(x, x_top..=x_end), S, "x")?;
    if has_y {
        lay.belt_line(data, &t.belt, &column(y, y_top..=y_end), S, "y")?;
    }
    if two {
        lay.belt_line(data, &t.belt, &column(oe, out_top..=end - 1), S, "out")?;
        let floor: Vec<_> = (1..=oe).rev().map(|x| (x, end)).collect();
        lay.belt_line(data, &t.belt, &floor, W, "merge")?;
        out_end = end;
    }
    lay.belt_line(data, &t.belt, &column(0, 0..=out_end), N, "return")?;
    lay.ports.push(Port::new("out", "out", vec![spec.product.clone()], 0, 0, N, spec.rate));

    lay.info = json!({"kind":"assembler_direct","product":spec.product,"rate":spec.rate,
        "recipe":spec.recipe,"feeder":spec.feeder,"machines":spec.machines,"feeders":spec.feeders()})
    .as_object()
    .cloned()
    .unwrap_or_default();
    Ok(lay)
}

/// Params of a direct module share the `module` step kind with `Chain`.
pub fn is_direct(params: &Json) -> bool {
    params.get("feeder").is_some_and(Json::is_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::solver::{self, Assembler, SolveRequest};
    use crate::geometry::templates::base::{check_power, inserter_tiles, simulate_flow};

    fn sized(product: &str, item: &str, rate: f64, assembler: &str, inserter: &str) -> (Direct, GameData) {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut request = SolveRequest::new(product, rate);
        request.assembler = Assembler::Name(assembler.into());
        request.surface = Some("nauvis".into());
        let solved = solver::solve(&request, &data).unwrap();
        let consumer = solved.step(product).unwrap().clone();
        let all = solved.step(item).unwrap();
        // Only this consumer's share of the intermediate.
        let share = consumer.inputs[item] / all.outputs[item];
        let mut feeder = all.clone();
        feeder.machines_exact *= share;
        feeder.inputs.values_mut().for_each(|v| *v *= share);
        feeder.outputs.values_mut().for_each(|v| *v *= share);
        let tiers = Tiers { inserter: inserter.into(), ..Tiers::default() };
        let spec = Direct::fit(&consumer, &feeder, item, product, &tiers, &data).unwrap();
        (spec, (*data).clone())
    }

    fn check(spec: &Direct, data: &GameData) -> Layout {
        let lay = build(spec.clone(), data).unwrap();
        let name = format!("{} x{}", spec.product, spec.machines);
        assert!(lay.collisions().is_empty(), "{name}: {:?}\n{}", lay.collisions(), lay.ascii(false, None));
        let flow = simulate_flow(&lay, data, None);
        assert!(flow.ok(), "{name}: {:?}\n{}", flow.issues, lay.ascii(false, None));
        assert_eq!(flow.machines_ok, spec.machines + spec.feeders(), "{name}");
        let power = check_power(&lay, data, &[]);
        assert!(power.ok(), "{name}: {power:?}\n{}", lay.ascii(false, None));
        assert_eq!(lay.size().1, spec.depth(), "{name}\n{}", lay.ascii(false, None));
        assert_eq!(lay.entities.iter().find_map(|e| e.recipe.as_deref()), Some(spec.recipe.as_str()));
        lay
    }

    const CASES: &[(&str, &str, f64, &str)] = &[
        ("automation-science-pack", "iron-gear-wheel", 0.5, "assembling-machine-1"),
        ("automation-science-pack", "iron-gear-wheel", 0.2, "assembling-machine-2"),
        ("transport-belt", "iron-gear-wheel", 0.2, "assembling-machine-2"),
        ("inserter", "iron-gear-wheel", 0.2, "assembling-machine-2"),
        ("engine-unit", "iron-gear-wheel", 0.067, "assembling-machine-2"),
        ("electronic-circuit", "copper-cable", 0.2, "assembling-machine-2"),
        ("electronic-circuit", "copper-cable", 0.558, "assembling-machine-2"),
        ("electronic-circuit", "copper-cable", 3.6, "assembling-machine-2"),
        ("advanced-circuit", "copper-cable", 0.1, "assembling-machine-2"),
        ("advanced-circuit", "copper-cable", 0.3, "assembling-machine-2"),
        ("space-platform-foundation", "copper-cable", 0.0667, "assembling-machine-2"),
    ];

    #[test]
    fn every_size_is_fed_powered_and_free_of_collisions() {
        for &(product, item, rate, assembler) in CASES {
            for inserter in ["inserter", "fast-inserter"] {
                let (spec, data) = sized(product, item, rate, assembler, inserter);
                check(&spec, &data);
                for per_feeder in 1..=2 {
                    for machines in 1..=MAX_UNITS * per_feeder {
                        check(&Direct { machines, per_feeder, ..spec.clone() }, &data);
                    }
                }
            }
        }
    }

    #[test]
    fn arms_and_machines_carry_the_requested_flow() {
        for &(product, item, rate, assembler) in CASES {
            for inserter in ["inserter", "fast-inserter"] {
                let (spec, data) = sized(product, item, rate, assembler, inserter);
                let lay = check(&spec, &data);
                let recipe = &data.recipes[&spec.recipe];
                let amount = |list: &[crate::rules::gamedata::Amount], name: &str| {
                    list.iter().filter(|a| a.name == name).map(|a| a.amount).sum::<f64>()
                };
                let speed = data.machines[assembler].speed;
                let made = &data.recipes[&spec.feeder];
                let crafts = rate / amount(&recipe.products, product);
                let each = crafts / spec.machines as f64;
                assert!(each <= speed / recipe.time + 1e-9, "{product} machine");
                let handed = each * amount(&recipe.ingredients, item);
                let arm = data.inserters[inserter].items_per_s(1);
                assert!(handed <= spec.link_arms as f64 * arm + 1e-9, "{product} link");
                assert!(each * amount(&recipe.products, product) <= spec.out_arms as f64 * arm + 1e-9, "{product} out");
                let feeder_out = handed * spec.per_feeder as f64;
                assert!(feeder_out <= speed / made.time * made.products[0].amount + 1e-9, "{product} feeder");
                let raw = feeder_out * made.ingredients[0].amount / made.products[0].amount;
                let side = if spec.y_items.is_empty() { arm } else { arm.min(data.inserters[LONG].items_per_s(1)) };
                assert!(raw <= spec.feeder_arms as f64 * side + 1e-9, "{product} raw");
                // Intermediates never touch a belt.
                let direct = lay.entities.iter().filter(|e| e.role == "direct").count() as i64;
                assert_eq!(direct, spec.machines * spec.link_arms, "{product}");
                assert!(lay.ports.iter().all(|p| p.items != [item.to_string()]));
            }
        }
    }

    #[test]
    fn one_machine_modules_stay_within_the_old_depth() {
        for &(product, item, rate, assembler) in CASES {
            let (spec, _) = sized(product, item, rate, assembler, "inserter");
            if spec.machines == 1 {
                assert!(spec.depth() <= 9, "{product} is {} deep", spec.depth());
            }
        }
        let (orbit, _) = sized("electronic-circuit", "copper-cable", 3.6, "assembling-machine-2", "inserter");
        assert!(orbit.machines + orbit.feeders() <= 14 && orbit.depth() <= 30, "{}", orbit.depth());
    }

    #[test]
    fn long_arms_only_reach_over_the_other_belt() {
        let (spec, data) = sized("advanced-circuit", "copper-cable", 0.3, "assembling-machine-2", "inserter");
        let lay = check(&spec, &data);
        let belts: std::collections::HashSet<_> =
            lay.entities.iter().filter(|e| e.name == "transport-belt").map(|e| e.tile()).collect();
        let long: Vec<_> = lay.entities.iter().filter(|e| e.name == LONG).collect();
        assert!(!long.is_empty());
        assert!(long.iter().all(|e| belts.contains(&inserter_tiles(e, &data).0)));
    }

    #[test]
    fn split_respects_lanes_and_keeps_the_total() {
        let (spec, data) = sized("electronic-circuit", "copper-cable", 9.0, "assembling-machine-2", "inserter");
        let parts = spec.split(&data).unwrap();
        assert!(parts.len() >= 2);
        assert_eq!(parts.iter().map(|p| p.machines).sum::<i64>(), spec.machines);
        assert!((parts.iter().map(|p| p.rate).sum::<f64>() - 9.0).abs() < 1e-9);
        for part in &parts {
            assert!(part.rates.values().all(|r| *r <= 7.5 + 1e-9) && part.feeders() <= MAX_UNITS);
            check(part, &data);
        }
    }

    #[test]
    fn four_belt_items_are_refused() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut request = SolveRequest::new("rocket-turret", 0.1);
        request.surface = Some("nauvis".into());
        let Ok(solved) = solver::solve(&request, &data) else { return };
        let (Some(turret), Some(gear)) = (solved.step("rocket-turret"), solved.step("iron-gear-wheel")) else { return };
        assert!(Direct::fit(turret, gear, "iron-gear-wheel", "rocket-turret", &Tiers::default(), &data).is_none());
    }
}
