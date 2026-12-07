use super::{
    base::{Layout, Port, E, N, S, W},
    production::Tiers,
    sa_machines::{add_heat_pipes, ensure_connected_power},
};
use crate::core::{Error, Result};
use crate::rules::GameData;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::json;

pub(crate) const SCRAP: &str = "scrap";
const RECYCLER: &str = "recycler";
pub(crate) const EGG: &str = "biter-egg";
pub(crate) const BIOFLUX: &str = "bioflux";
const SCRAP_PRODUCTS: &[(&str, f64)] = &[
    ("holmium-ore", 0.01),
    ("processing-unit", 0.02),
    ("low-density-structure", 0.02),
    ("advanced-circuit", 0.03),
    ("battery", 0.04),
    ("steel-plate", 0.04),
    ("ice", 0.05),
    ("stone", 0.04),
    ("concrete", 0.06),
    ("solid-fuel", 0.07),
    ("copper-cable", 0.03),
    ("iron-gear-wheel", 0.20),
];

pub(crate) fn yields(item: &str) -> Option<(f64, &'static [(&'static str, f64)])> {
    Some(match item {
        SCRAP => (2.5, SCRAP_PRODUCTS),
        "iron-gear-wheel" => (4.0, &[("iron-plate", 0.5)]),
        "low-density-structure" => (
            8.0 / 15.0,
            &[
                ("copper-plate", 5.0),
                ("plastic-bar", 1.25),
                ("steel-plate", 0.5),
            ],
        ),
        "processing-unit" => (
            0.8,
            &[("electronic-circuit", 5.0), ("advanced-circuit", 0.5)],
        ),
        "advanced-circuit" => (
            8.0 / 6.0,
            &[
                ("plastic-bar", 0.5),
                ("copper-cable", 1.0),
                ("electronic-circuit", 0.5),
            ],
        ),
        "concrete" => (0.8, &[("stone-brick", 0.125), ("iron-ore", 0.025)]),
        _ => return None,
    })
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ScrapSort {
    pub recyclers: i64,
    pub input_item: String,
    pub in_rate: Option<f64>,
    pub outputs: Vec<String>,
    #[serde(flatten)]
    pub tiers: Tiers,
    pub void_recyclers: i64,
    #[serde(default)]
    pub modules: Vec<String>,
    #[serde(default)]
    pub aquilo_heat: bool,
}

pub(crate) fn recycler(spec: &ScrapSort, data: &GameData) -> Result<Layout> {
    let (per, recipe_yields) = yields(&spec.input_item)
        .ok_or_else(|| Error::Command(format!("没有 {} 的回收产率数据", spec.input_item)))?;
    if !(1..=64).contains(&spec.recyclers) || !(0..=8).contains(&spec.void_recyclers) {
        return Err(Error::Command(
            "回收模块支持 1–64 台工作回收机及最多 8 台溢流回收机".into(),
        ));
    }
    let t = &spec.tiers;
    let cap = data
        .belts
        .get(&t.belt)
        .ok_or_else(|| Error::Key(t.belt.clone()))?
        .items_per_s;
    let rate = spec.in_rate.unwrap_or(per * spec.recyclers as f64).min(cap);
    if !rate.is_finite() || rate <= 0.0 {
        return Err(Error::Command("回收来料速率无效".into()));
    }
    let ug = data.underground_for(&t.belt)?;
    let splitter = data.splitter_for(&t.belt)?;
    let main_row = 9;
    let mut lay = Layout {
        name: format!("recycle:{}", spec.input_item),
        ..Default::default()
    };
    let row = |lay: &mut Layout, y, x1, x2, d, role| -> Result<()> {
        let mut cells: Vec<_> = (x1..=x2).map(|x| (x, y)).collect();
        if d == W {
            cells.reverse();
        }
        lay.belt_line(data, &t.belt, &cells, d, role)
    };
    let col = |lay: &mut Layout, x, y1, y2, d, role| -> Result<()> {
        let mut cells: Vec<_> = (y1..=y2).map(|y| (x, y)).collect();
        if d == N {
            cells.reverse();
        }
        lay.belt_line(data, &t.belt, &cells, d, role)
    };
    let mut output_rates = IndexMap::new();
    lay.place(data, &t.belt, 3, 7, E, "sort")?;
    for (index, item) in spec.outputs.iter().enumerate() {
        let x = 4 + 3 * index as i64;
        let yield_ = recipe_yields
            .iter()
            .find(|(name, _)| *name == item.as_str())
            .map(|(_, n)| *n)
            .ok_or_else(|| Error::Command(format!("{} 不回收出 {item}", spec.input_item)))?;
        lay.place_with(data, &splitter, x, 6, E, "sort", |e| {
            e.filter = Some(item.clone());
            e.out_prio = Some("left".into());
        })?;
        row(&mut lay, 7, x + 1, x + 2, E, "sort")?;
        col(&mut lay, x + 1, 5, 6, N, "out")?;
        lay.place_with(data, &splitter, x + 1, 4, N, "overflow", |e| {
            e.out_prio = Some("left".into())
        })?;
        tunnel(&mut lay, data, &ug, (x + 1, 3), (x + 1, 1), N)?;
        lay.place(data, &t.belt, x + 1, 0, N, "out")?;
        lay.place(data, &t.belt, x + 2, 3, N, "overflow")?;
        output_rates.insert(item.clone(), rate * yield_);
        lay.ports.push(Port::new(
            "out",
            &format!("out_{item}"),
            vec![item.clone()],
            x + 1,
            0,
            N,
            rate * yield_,
        ));
    }
    let end = 4 + 3 * spec.outputs.len() as i64;
    col(&mut lay, end, 3, 7, N, "overflow")?;
    let last = 5 + 3 * (spec.recyclers - 1);
    let void_start = last + 3;
    let void_return = void_start + 3 * spec.void_recyclers;
    let turn = if spec.void_recyclers > 0 {
        (end + 1).max(void_return + 2)
    } else {
        end + 1
    };
    row(
        &mut lay,
        2,
        if spec.outputs.is_empty() { end } else { 6 },
        turn - 1,
        E,
        "overflow",
    )?;
    if spec.void_recyclers > 0 {
        // Incoming overflow enters the north (right) input of a west-facing priority splitter
        // while the void-recycler return belt enters the south (left) input with `in_prio=left`.
        // Giving the self-recycling return loop strict input priority prevents waste from
        // saturating the return belt and deadlocking the upstream scrap recyclers.
        col(&mut lay, turn, 2, main_row - 2, S, "overflow")?;
        row(&mut lay, main_row - 1, void_return + 1, turn, W, "overflow")?;
        lay.place_with(data, &splitter, void_return, main_row - 1, W, "overflow", |e| {
            e.in_prio = Some("left".into());
            e.out_prio = Some("left".into());
        })?;
        row(&mut lay, main_row, void_start, void_return - 1, W, "overflow")?;
        for index in 0..spec.void_recyclers {
            let x = void_start + 3 * index;
            lay.place(data, &t.inserter, x, main_row + 1, N, "overflow")?;
            lay.place(data, &t.inserter, x + 1, main_row + 1, N, "overflow")?;
            lay.place(data, RECYCLER, x, main_row + 2, S, "overflow")?;
        }
        row(
            &mut lay,
            main_row + 6,
            void_start,
            void_return,
            E,
            "overflow",
        )?;
        col(&mut lay, void_return + 1, main_row + 1, main_row + 6, N, "overflow")?;
        lay.place(data, &t.belt, void_return + 1, main_row, W, "overflow")?;
    } else {
        lay.place(data, &t.belt, turn, 2, E, "overflow")?;
        lay.ports
            .push(Port::new("out", "overflow", vec![], turn, 2, E, 0.0).external());
    }
    let input = if spec.input_item == SCRAP {
        col(&mut lay, 1, main_row + 1, main_row + 6, N, "in")?;
        Port::new(
            "in",
            "in",
            vec![spec.input_item.clone()],
            1,
            main_row + 6,
            N,
            rate,
        )
        .external()
    } else {
        col(&mut lay, 1, 0, main_row - 1, S, "in")?;
        Port::new("in", "in", vec![spec.input_item.clone()], 1, 0, S, rate)
    };
    row(&mut lay, main_row, 1, last + 1, E, "in")?;
    for index in 0..spec.recyclers {
        let x = 5 + 3 * index;
        lay.place(data, &t.inserter, x, main_row + 1, N, "in")?;
        lay.place(data, &t.inserter, x + 1, main_row + 1, N, "in")?;
        lay.place_with(data, RECYCLER, x, main_row + 2, S, "recycler", |e| {
            if spec.input_item == SCRAP && data.recipes.contains_key("scrap-recycling") {
                e.recipe = Some("scrap-recycling".into());
            } else {
                e.smelts = Some(spec.input_item.clone());
            }
            e.modules = (!spec.modules.is_empty()).then(|| spec.modules.clone());
        })?;
    }
    // A south-facing 2x4 recycler drops onto (x + 1, y + 4), so the collection belt must cover last + 1.
    row(&mut lay, main_row + 6, 4, last + 1, W, "mixed")?;
    col(&mut lay, 3, main_row + 2, main_row + 6, N, "mixed")?;
    tunnel(&mut lay, data, &ug, (3, main_row + 1), (3, main_row - 1), N)?;
    lay.ports.push(input);
    // Keep a pole at the bus-facing edge. The recycler's internal consumers
    // are too far south for their local poles to reach the bus spine directly.
    lay.place(data, &t.pole, 2, 0, N, "power")?;
    ensure_connected_power(&mut lay, data, &t.pole)?;
    if spec.aquilo_heat {
        lay = add_heat_pipes(&lay, data)?;
    }
    lay.info = crate::world::store::map_from(
        json!({"kind":"sa_scrap_recycler","input":spec.input_item,
        "in_rate":rate,"outputs":output_rates,"recyclers":spec.recyclers,"void_recyclers":spec.void_recyclers}),
    );
    Ok(lay)
}

fn tunnel(
    lay: &mut Layout,
    data: &GameData,
    ug: &str,
    input: (i64, i64),
    output: (i64, i64),
    d: i64,
) -> Result<()> {
    for ((x, y), mode) in [(input, "input"), (output, "output")] {
        lay.place_with(data, ug, x, y, d, "tunnel", |e| e.ug = Some(mode.into()))?;
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Agriculture {
    pub crop: String,
    pub towers: i64,
    #[serde(flatten)]
    pub tiers: Tiers,
    #[serde(default)]
    pub compact: bool,
    #[serde(default)]
    pub aquilo_heat: bool,
    #[serde(default)]
    pub detached: bool,
}

pub(crate) fn harvest_rate(crop: &str) -> f64 {
    47.0 * 0.6
        * if crop == "wood" {
            4.0 / 600.0
        } else {
            50.0 / 300.0
        }
}

pub(crate) fn fruit_processing_seed(recipe: &str) -> Option<&'static str> {
    match recipe {
        "jellynut-processing" => Some("jellynut-seed"),
        "yumako-processing" => Some("yumako-seed"),
        _ => None,
    }
}

pub(crate) fn farm(spec: &Agriculture, data: &GameData) -> Result<Layout> {
    let (seed, soil) = match spec.crop.as_str() {
        "yumako" => ("yumako-seed", "artificial-yumako-soil"),
        "jellynut" => ("jellynut-seed", "artificial-jellynut-soil"),
        "wood" => ("tree-seed", "landfill"),
        _ => return Err(Error::Command("农业塔支持 yumako、jellynut 或 wood".into())),
    };
    if !(1..=16).contains(&spec.towers) {
        return Err(Error::Command("农业块需要 1–16 座农业塔".into()));
    }
    let t = &spec.tiers;
    let mut lay = Layout {
        name: format!("farm:{}", spec.crop),
        ..Default::default()
    };
    let pitch = if spec.compact { 9 } else { 21 };
    let last = 3 + pitch * (spec.towers - 1);
    let rate = spec.towers as f64 * harvest_rate(&spec.crop);
    lay.place(data, &t.belt, 1, 0, S, "seed")?;
    lay.belt_line(
        data,
        &t.belt,
        &(1..=last + 1).map(|x| (x, 1)).collect::<Vec<_>>(),
        E,
        "seed",
    )?;
    lay.belt_line(
        data,
        &t.belt,
        &(1..=last + 2).rev().map(|x| (x, 7)).collect::<Vec<_>>(),
        W,
        "fruit",
    )?;
    lay.belt_line(
        data,
        &t.belt,
        &(0..=7).rev().map(|y| (0, y)).collect::<Vec<_>>(),
        N,
        "fruit",
    )?;
    lay.belt_line(
        data,
        &t.belt,
        &(7..=last + 5).map(|x| (x, 9)).collect::<Vec<_>>(),
        E,
        "spoilage",
    )?;
    let ug = data.underground_for(&t.belt)?;
    for k in 0..spec.towers {
        let x = 3 + k * pitch;
        lay.place_with(data, "agricultural-tower", x, 3, N, "agriculture", |e| {
            e.smelts = Some(spec.crop.clone());
        })?;
        for (item, ax, ay, d) in [
            (seed, x + 1, 2, N),
            (spec.crop.as_str(), x + 1, 6, N),
            ("spoilage", x + 3, 5, W),
        ] {
            lay.place_with(data, &t.inserter, ax, ay, d, "agriculture-transfer", |e| {
                e.filter = Some(item.into());
                if item == "spoilage" {
                    e.spoil_priority = Some("spoiled-first".into());
                }
            })?;
        }
        lay.place_with(data, &t.inserter, x + 3, 4, W, "agriculture-purge", |e| {
            e.filters = Some(vec!["wood".into(), "spoilage".into()]);
            e.spoil_priority = Some("spoiled-first".into());
        })?;
        lay.place(data, "steel-chest", x + 4, 4, N, "agriculture-purge")?;
        lay.place(data, &t.belt, x + 4, 5, S, "spoilage")?;
        tunnel(&mut lay, data, &ug, (x + 4, 6), (x + 4, 8), S)?;
        for y in [2, 6] {
            lay.place(data, &t.pole, x + 3, y, N, "power")?;
        }
    }
    let seed_rate = rate * 1.1 / if spec.crop == "wood" { 4.0 } else { 50.0 };
    let mut out_port = Port::new("out", "out", vec![spec.crop.clone()], 0, 0, N, rate);
    out_port.external = spec.detached;
    lay.ports.extend([
        Port::new("in", "in_seed", vec![seed.into()], 1, 0, S, seed_rate).external(),
        out_port,
        Port::new(
            "out",
            "out_spoilage",
            vec!["spoilage".into()],
            last + 5,
            9,
            E,
            0.2,
        )
        .external(),
    ]);
    ensure_connected_power(&mut lay, data, &t.pole)?;
    if spec.aquilo_heat {
        lay = add_heat_pipes(&lay, data)?;
    }
    lay.info = crate::world::store::map_from(json!({"kind":"sa_ag_farm","crop":spec.crop,
        "seed":seed,"soil_tile":soil,"towers":spec.towers,"rate":rate}));
    Ok(lay)
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Captive {
    pub count: i64,
    #[serde(flatten)]
    pub tiers: Tiers,
    pub turrets_per_spawner: i64,
    pub egg_burner: bool,
}

pub(crate) fn captive(spec: &Captive, data: &GameData) -> Result<Layout> {
    if !(1..=16).contains(&spec.count) || !(0..=4).contains(&spec.turrets_per_spawner) {
        return Err(Error::Command(
            "驯化虫巢需要 1–16 座，每座最多 4 台游戏炮塔".into(),
        ));
    }
    let mut lay = Layout {
        name: "captive_spawner".into(),
        ..Default::default()
    };
    let t = &spec.tiers;
    let last = 2 + 7 * (spec.count - 1);
    lay.belt_line(data, &t.belt, &[(1, 0), (1, 1)], S, "fuel")?;
    lay.belt_line(
        data,
        &t.belt,
        &(1..=last + 2).map(|x| (x, 2)).collect::<Vec<_>>(),
        E,
        "fuel",
    )?;
    lay.belt_line(
        data,
        &t.belt,
        &(2..=last + 3).rev().map(|x| (x, 10)).collect::<Vec<_>>(),
        W,
        "egg",
    )?;
    if spec.egg_burner {
        let splitter = data.splitter_for(&t.belt)?;
        lay.place_with(data, &splitter, 1, 10, W, "egg-overflow", |e| {
            e.out_prio = Some("right".into())
        })?;
        lay.place(data, &t.belt, 0, 11, W, "egg-overflow")?;
        lay.place(data, &t.inserter, -1, 11, E, "egg-overflow")?;
        lay.place(data, "heating-tower", -4, 10, N, "egg-overflow")?;
    } else {
        lay.place(data, &t.belt, 1, 10, W, "egg")?;
    }
    lay.belt_line(
        data,
        &t.belt,
        &(0..=10).rev().map(|y| (0, y)).collect::<Vec<_>>(),
        N,
        "egg",
    )?;
    for k in 0..spec.count {
        let x = 2 + 7 * k;
        lay.place_with(data, "captive-biter-spawner", x, 4, N, "captive", |e| {
            e.recipe = data.recipes.contains_key(EGG).then(|| EGG.into());
        })?;
        for (item, dx, y) in [(BIOFLUX, 2, 3), (EGG, 1, 9), (EGG, 3, 9)] {
            lay.place_with(data, &t.inserter, x + dx, y, N, "captive-transfer", |e| {
                e.filter = Some(item.into())
            })?;
        }
        for (dx, y, d) in [(0, 11, N), (3, 11, N), (0, 0, S), (3, 0, S)]
            .into_iter()
            .take(spec.turrets_per_spawner as usize)
        {
            lay.place(data, "laser-turret", x + dx, y, d, "guard")?;
        }
        for y in [3, 11] {
            lay.place(data, &t.pole, x + 5, y, N, "power")?;
        }
    }
    lay.ports.extend([
        Port::new(
            "in",
            BIOFLUX,
            vec![BIOFLUX.into()],
            1,
            0,
            S,
            spec.count as f64 * 0.02,
        ),
        Port::new(
            "out",
            "out",
            vec![EGG.into()],
            0,
            0,
            N,
            spec.count as f64 / 6.0,
        ),
    ]);
    ensure_connected_power(&mut lay, data, &t.pole)?;
    let (x, y, _, _) = lay.bbox();
    Ok(lay.moved(-x, -y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::bus_layout::BusManager;

    #[test]
    fn jellynut_farm_validates_its_seed_and_both_outputs_on_the_bus() {
        let data = crate::rules::gamedata::bundled_space_age();
        let spec = Agriculture {
            crop: "jellynut".into(), towers: 1, tiers: Tiers::default(),
            compact: false, aquilo_heat: false, detached: false,
        };
        let layout = farm(&spec, &data).unwrap();
        let mut bus = BusManager::create(
            0, 0, &[], &spec.tiers.belt, 6, 4, &spec.tiers.pole, &Default::default(), data, true,
        ).unwrap();
        let placed = bus.add_module(&layout, Some("p1:s1"), "sa_ag_farm", None).unwrap();
        assert!(placed.module.external.contains(&"in_seed".to_string()));
        assert!(placed.module.external.contains(&"out_spoilage".to_string()));
    }

    #[test]
    fn compact_recycler_catches_every_drop_tile_and_mounts_cleanly_on_the_bus() {
        use super::super::base::check_power;
        let data = crate::rules::gamedata::bundled_space_age();
        let cases = [
            (
                SCRAP,
                3,
                2,
                vec![
                    "holmium-ore", "ice", "stone", "battery", "copper-cable",
                    "iron-gear-wheel", "low-density-structure",
                ],
                true,
            ),
            (
                "low-density-structure",
                1,
                1,
                vec!["copper-plate", "plastic-bar"],
                false,
            ),
            ("iron-gear-wheel", 1, 1, vec!["iron-plate"], false),
            (SCRAP, 2, 0, vec!["holmium-ore"], true),
        ];
        for (input_item, recyclers, void_recyclers, outputs, expect_ext_south) in cases {
            let spec = ScrapSort {
                recyclers,
                input_item: input_item.into(),
                in_rate: None,
                outputs: outputs.iter().map(|s| (*s).into()).collect(),
                tiers: Tiers::default(),
                void_recyclers,
                modules: vec![],
                aquilo_heat: false,
            };
            let layout = recycler(&spec, &data).unwrap_or_else(|e| panic!("{input_item}: {e}"));
            assert!(layout.collisions().is_empty(), "{input_item}: {:?}", layout.collisions());
            let (_, h) = layout.size();
            assert!(h <= 16, "{input_item} height {h} > 16");
            let power = check_power(&layout, &data, &[]);
            assert_eq!(power.components, 1, "{input_item}");
            assert!(power.unpowered.is_empty(), "{input_item}: {:?}", power.unpowered);
            for port in &layout.ports {
                assert!(!layout.occupied(port.outside()), "{input_item} port {} blocked", port.name);
            }
            // Verify every south-facing recycler's Factorio 2.1 drop tile (x + 1, y + 4) lands on a belt.
            let belts: std::collections::HashSet<_> = layout
                .entities
                .iter()
                .filter(|e| e.name == spec.tiers.belt)
                .map(|e| (e.x, e.y))
                .collect();
            for e in layout.entities.iter().filter(|e| e.name == RECYCLER) {
                assert!(
                    belts.contains(&(e.x + 1, e.y + 4)),
                    "{input_item} recycler at ({},{}) drops on empty tile ({},{})",
                    e.x, e.y, e.x + 1, e.y + 4
                );
            }
            let in_port = layout.ports.iter().find(|p| p.name == "in").unwrap();
            assert_eq!(in_port.external, expect_ext_south, "{input_item}");
            if expect_ext_south {
                assert_eq!(in_port.d, N, "{input_item} external scrap inlet should enter from south");
            }
            let initial_lanes: Vec<String> = if expect_ext_south {
                vec![]
            } else {
                vec![input_item.into()]
            };
            let supply: IndexMap<String, f64> = initial_lanes
                .iter()
                .map(|it| (it.clone(), 5.0))
                .collect();
            let mut bus = BusManager::create(
                0, 0, &initial_lanes, &spec.tiers.belt, 6, 4, &spec.tiers.pole, &supply,
                data.clone(), true,
            ).unwrap();
            let placed = bus.add_module(&layout, Some("p1:s1"), "sa_scrap_recycler", None)
                .unwrap_or_else(|e| panic!("{input_item} bus mount: {e}"));
            assert!(placed.report.ok(), "{input_item}: {:?}", placed.report);
            // Verify offline flow simulation actually propagates recycled products out of every output port.
            let mut ext = IndexMap::new();
            ext.insert("in".into(), vec![input_item.into()]);
            let flow = crate::geometry::templates::base::simulate_flow(&layout, &data, Some(&ext));
            assert!(flow.issues.is_empty(), "{input_item} flow issues: {:?}", flow.issues);
            for out in &spec.outputs {
                let port_name = format!("out_{out}");
                let got = flow.port_items.get(&port_name).cloned().unwrap_or_default();
                assert!(got.contains(out), "{input_item} port {port_name} missing {out}: got {got:?}");
            }
        }
    }

    #[test]
    fn scrap_recycler_void_loop_prioritizes_return_belt_without_collisions() {
        use super::super::base::check_power;
        let data = crate::rules::gamedata::bundled_space_age();
        let spec = ScrapSort {
            recyclers: 8,
            input_item: SCRAP.into(),
            in_rate: None,
            outputs: vec![
                "holmium-ore".into(),
                "low-density-structure".into(),
                "battery".into(),
                "ice".into(),
                "stone".into(),
                "copper-cable".into(),
                "iron-gear-wheel".into(),
            ],
            tiers: Tiers::default(),
            void_recyclers: 4,
            modules: vec![],
            aquilo_heat: false,
        };
        let layout = recycler(&spec, &data).unwrap();
        assert!(layout.collisions().is_empty(), "collisions: {:?}", layout.collisions());
        let (_, h) = layout.size();
        assert!(h <= 16, "height {h} > 16");
        let power = check_power(&layout, &data, &[]);
        assert_eq!(power.components, 1);
        assert!(power.unpowered.is_empty(), "unpowered: {:?}", power.unpowered);
        let void_merger = layout
            .entities
            .iter()
            .find(|e| e.role == "overflow" && e.d == W && e.in_prio.as_deref() == Some("left"))
            .expect("void loop must merge return belt through a west-facing in_prio=left splitter");
        assert_eq!(void_merger.out_prio.as_deref(), Some("left"));
        let mut ext = IndexMap::new();
        ext.insert("in".into(), vec![SCRAP.into()]);
        let flow = crate::geometry::templates::base::simulate_flow(&layout, &data, Some(&ext));
        assert!(flow.issues.is_empty(), "flow issues: {:?}", flow.issues);
    }
}
