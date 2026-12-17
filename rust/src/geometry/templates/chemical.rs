use super::base::{check_power, opposite, Layout, Port, E, N, S, W};
use super::fluids::{check_sa_fluids, fluid_role, sa_fluid_boxes, PIPE, PUMP, TANK};
use crate::core::{Error, Result};
use crate::rules::GameData;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// Default storage-tank level above which an overflow cracking pump enables.
/// Storage tanks hold 25,000 fluid, so 15,000 reserves 60% for non-cracking
/// consumers (e.g. lubricant / solid-fuel) while leaving 10,000 headroom.
pub const DEFAULT_CRACK_GATE_THRESHOLD: i64 = 15_000;

/// Pure-vanilla circuit gate on a single fluid input: external manifold feeds a
/// `storage-tank` wired with red circuit wire to a `pump` (`fluid > threshold`)
/// feeding the chemical plant.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct FluidGate {
    pub fluid: String,
    pub threshold: i64,
}

/// Single-machine cell with labeled, isolated fluid stubs and separate solid belts.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ChemicalCell {
    pub recipe: String,
    pub machine: String,
    pub inputs: IndexMap<String, f64>,
    pub outputs: IndexMap<String, f64>,
    pub belt: String,
    pub inserter: String,
    pub pole: String,
    #[serde(default)]
    pub modules: Vec<String>,
}

pub fn build(spec: &ChemicalCell, data: &GameData) -> Result<Layout> {
    build_with_options(spec, data, &[], false, None)
}

/// Aquilo 防冻单机化工单元：在保持流体/固体口清空与电网连通的前提下自动铺设连通热管。
pub fn build_heated(spec: &ChemicalCell, data: &GameData) -> Result<Layout> {
    build_with_options(spec, data, &[], true, None)
}

#[allow(dead_code)]
pub fn build_gated(
    spec: &ChemicalCell,
    data: &GameData,
    fluid_gate: &FluidGate,
    aquilo_heat: bool,
) -> Result<Layout> {
    build_with_options(spec, data, &[], aquilo_heat, Some(fluid_gate))
}

#[allow(dead_code)]
pub(super) fn build_with_beacon(spec: &ChemicalCell, data: &GameData, modules: &[String]) -> Result<Layout> {
    build_with_options(spec, data, modules, false, None)
}

pub(super) fn build_with_options(
    spec: &ChemicalCell,
    data: &GameData,
    modules: &[String],
    aquilo_heat: bool,
    fluid_gate: Option<&FluidGate>,
) -> Result<Layout> {
    let recipe = data.recipes.get(&spec.recipe).ok_or_else(|| Error::Key(spec.recipe.clone()))?;
    let machine = data.machine_of(&spec.machine).ok_or_else(|| Error::Key(spec.machine.clone()))?;
    let solid_in: Vec<_> = recipe.ingredients.iter().filter(|a| a.kind == "item").collect();
    let solid_out: Vec<_> = recipe.products.iter().filter(|a| a.kind == "item").collect();
    let fluid_io = recipe.ingredients.iter().chain(&recipe.products).filter(|a| a.kind == "fluid").count();
    if !matches!(spec.machine.as_str(), "oil-refinery" | "chemical-plant" | "cryogenic-plant" | "electromagnetic-plant"
        | "assembling-machine-2" | "assembling-machine-3")
        || !recipe.categories.iter().any(|c| machine.categories.contains(c))
        || solid_in.len() > 3 || solid_out.len() > 1 || fluid_io == 0
        || spec.inputs.values().chain(spec.outputs.values()).any(|r| !r.is_finite() || *r <= 0.0)
    {
        return Err(Error::Value(format!("配方 {} 不符合紧凑化工模板", spec.recipe)));
    }
    if let Some(gate) = fluid_gate {
        if gate.threshold <= 0 || !solid_out.is_empty() {
            return Err(Error::Value(format!("配方 {} 的流体储罐闸门参数无效", spec.recipe)));
        }
    }
    let mut lay = Layout { name: format!("chemical:{}", spec.recipe), ..Default::default() };
    let (x, y) = (if solid_in.len() > 2 { 7 } else { 5 }, 5);
    let entity = lay.place_with(data, &spec.machine, x, y, N, "chemical-machine", |e| {
        e.recipe = Some(spec.recipe.clone());
        e.modules = (!spec.modules.is_empty()).then(|| spec.modules.clone());
    })?;
    let boxes = sa_fluid_boxes(&entity, data)
        .filter(|boxes| boxes.len() == fluid_io)
        .ok_or_else(|| Error::Value(format!("配方 {} 缺少完整流体口几何", spec.recipe)))?;
    let mut gated_applied = false;
    for fb in boxes {
        let (own, stub) = fb.points.first().copied()
            .ok_or_else(|| Error::Value("化工流体口没有可用连接格".into()))?;
        let fluid = fb.fluid.ok_or_else(|| Error::Value("化工流体口没有指定流体".into()))?;
        let outward = match (stub.0 - own.0, stub.1 - own.1) {
            (0, 1) => S,
            (0, -1) => N,
            (1, 0) => E,
            (-1, 0) => W,
            _ => return Err(Error::Value("化工流体口方向不受支持".into())),
        };
        let (dir, rates) = if fb.kind == "in" {
            (opposite(outward), &spec.inputs)
        } else {
            (outward, &spec.outputs)
        };
        let rate = *rates.get(&fluid).ok_or_else(|| Error::Value(format!("缺少 {fluid} 的计划速率")))?;
        let port_id = format!("{}:{fluid}", fb.kind);
        if let Some(gate) = fluid_gate.filter(|g| fb.kind == "in" && g.fluid == fluid) {
            if gated_applied || outward != N || stub.0 != x + entity.w - 1 {
                return Err(Error::Value(format!("配方 {} 的 {} 入口不支持东侧储罐闸门几何", spec.recipe, fluid)));
            }
            let role = fluid_role(&fluid);
            // Internal elbow pipe into the right-north machine input, fed by a
            // west-facing pump gated on an east-side storage tank (`fluid > threshold`).
            lay.place(data, PIPE, stub.0, stub.1, N, &role)?;
            let tank_x = stub.0 + 3;
            let tank_y = stub.1;
            let tank_center = (tank_x + 1, tank_y + 1);
            lay.place_with(data, PUMP, stub.0 + 1, stub.1, W, &role, |e| {
                e.gate = Some((tank_center.0, tank_center.1, fluid.clone(), gate.threshold));
            })?;
            lay.place(data, TANK, tank_x, tank_y, N, &role)?;
            let ext_stub = (tank_x, tank_y - 1);
            lay.place(data, PIPE, ext_stub.0, ext_stub.1, N, &role)?;
            lay.ports.push(Port::new(fb.kind, &port_id, vec![fluid], ext_stub.0, ext_stub.1, S, rate).external());
            gated_applied = true;
        } else {
            lay.place(data, PIPE, stub.0, stub.1, N, &fluid_role(&fluid))?;
            lay.ports.push(Port::new(fb.kind, &port_id, vec![fluid], stub.0, stub.1, dir, rate).external());
        }
    }
    if fluid_gate.is_some() && !gated_applied {
        return Err(Error::Value(format!("配方 {} 没有匹配的流体输入口用于储罐闸门", spec.recipe)));
    }
    let ug = if aquilo_heat { Some(data.underground_for(&spec.belt)?) } else { None };
    for (slot, item) in solid_in.iter().enumerate() {
        let slot = slot as i64;
        let belt_x = (x - 2) - 2 * slot;
        let row = y + slot;
        if let Some(ug_name) = ug.as_deref().filter(|_| row >= 5) {
            // Keep row y=2 open across vertical belt runs on Aquilo so `add_heat_pipes`
            // bridges northern fluid-pipe heat pipes inside y >= 0 instead of spilling to
            // y < 0 (which shifts bus ports off y=0 after `normalize()`).
            lay.place(data, &spec.belt, belt_x, 0, S, "in")?;
            lay.place_with(data, ug_name, belt_x, 1, S, "in", |e| e.ug = Some("input".into()))?;
            lay.place_with(data, ug_name, belt_x, 3, S, "in", |e| e.ug = Some("output".into()))?;
            let tail: Vec<_> = (4..row).map(|by| (belt_x, by)).collect();
            lay.belt_line(data, &spec.belt, &tail, S, "in")?;
        } else {
            let approach: Vec<_> = (0..row).map(|by| (belt_x, by)).collect();
            lay.belt_line(data, &spec.belt, &approach, S, "in")?;
        }
        let end: Vec<_> = (belt_x..x-1).map(|bx| (bx, row)).collect();
        // Both terminals face the machine, not the other ingredient's belt.
        lay.belt_line(data, &spec.belt, &end, E, "in")?;
        lay.place(data, &spec.inserter, x - 1, row, W, "in")?;
        let rate = *spec.inputs.get(&item.name).ok_or_else(|| Error::Value(format!("缺少 {} 的计划速率", item.name)))?;
        lay.ports.push(Port::new("in", &format!("in:{}", item.name), vec![item.name.clone()], belt_x, 0, S, rate));
    }
    if let Some(item) = solid_out.first() {
        let arm_x = x + entity.w;
        lay.place(data, &spec.inserter, arm_x, y, W, "out")?;
        let belt_x = arm_x + 1;
        if let Some(ug_name) = ug.as_deref().filter(|_| y >= 5) {
            let tail: Vec<_> = (4..=y).rev().map(|by| (belt_x, by)).collect();
            lay.belt_line(data, &spec.belt, &tail, N, "out")?;
            lay.place_with(data, ug_name, belt_x, 3, N, "out", |e| e.ug = Some("input".into()))?;
            lay.place_with(data, ug_name, belt_x, 1, N, "out", |e| e.ug = Some("output".into()))?;
            lay.place(data, &spec.belt, belt_x, 0, N, "out")?;
        } else {
            let approach: Vec<_> = (0..=y).rev().map(|by| (belt_x, by)).collect();
            lay.belt_line(data, &spec.belt, &approach, N, "out")?;
        }
        let rate = *spec.outputs.get(&item.name).ok_or_else(|| Error::Value(format!("缺少 {} 的计划速率", item.name)))?;
        lay.ports.push(Port::new("out", &format!("out:{}", item.name), vec![item.name.clone()], belt_x, 0, N, rate));
    }
    let pole_x = x + entity.w;
    lay.place(data, &spec.pole, pole_x, y + 1, N, "power")?;
    if !modules.is_empty() {
        let (bx, by) = if gated_applied { (x + entity.w + 1, y + 3) } else { (x + entity.w + 2, y + 1) };
        lay.place_with(data, "beacon", bx, by, N, "beacon", |beacon| {
            beacon.modules = Some(modules.to_vec());
        })?;
    }
    super::sa_machines::ensure_connected_power(&mut lay, data, &spec.pole)?;
    let power = check_power(&lay, data, &[]);
    if !power.unpowered.is_empty() || power.components != 1 {
        return Err(Error::Value("化工设备电网未覆盖或未连通".into()));
    }
    // Each fluid stub must reach only its matching machine fluid box.
    let report = check_sa_fluids(&lay.entities, data, true);
    if !report.issues.is_empty() {
        return Err(Error::Value(format!("化工流体口未通过离线检查: {:?}", report.issues)));
    }
    if aquilo_heat {
        lay = super::sa_machines::add_heat_pipes(&lay, data)?;
        if !lay.collisions().is_empty() {
            return Err(Error::Value(format!(
                "{} 的 Aquilo 热管出现实体碰撞: {:?}",
                spec.recipe,
                lay.collisions()
            )));
        }
        if lay.info.get("unheated").and_then(|v| v.as_u64()).unwrap_or(0) > 0 {
            return Err(Error::Value(format!(
                "{} 的 Aquilo 化工单元仍有未覆盖热管的易冻建筑",
                spec.recipe
            )));
        }
    }
    if let Some(port) = lay.ports.iter().find(|p| lay.occupied(p.outside())) {
        return Err(Error::Value(format!("{} 的化工端口 {} 外侧 {:?} 被占用",
            spec.recipe, port.name, port.outside())));
    }
    Ok(lay)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copt_oil_and_mixed_chemical_routes_have_independent_ports() {
        let data = crate::rules::gamedata::bundled_space_age();
        for (recipe, machine) in [
            ("advanced-oil-processing", "oil-refinery"),
            ("simple-coal-liquefaction", "oil-refinery"),
            ("plastic-bar", "chemical-plant"),
            ("sulfuric-acid", "chemical-plant"),
            ("processing-unit", "assembling-machine-2"),
            ("processing-unit", "assembling-machine-3"),
            ("rocket-fuel", "assembling-machine-2"),
            ("electrolyte", "electromagnetic-plant"),
        ] {
            let r = &data.recipes[recipe];
            let spec = ChemicalCell {
                recipe: recipe.into(), machine: machine.into(),
                inputs: r.ingredients.iter().map(|a| (a.name.clone(), a.amount)).collect(),
                outputs: r.products.iter().map(|a| (a.name.clone(), a.amount)).collect(),
                belt: "transport-belt".into(), inserter: "inserter".into(),
                pole: "small-electric-pole".into(), modules: vec![],
            };
            let lay = build(&spec, &data).unwrap_or_else(|e| panic!("{recipe}: {e}"));
            assert_eq!(lay.ports.len(), r.ingredients.len() + r.products.len());
            assert!(lay.ports.iter().all(|p| p.external == data.is_fluid(&p.items[0])));
            assert!(lay.ports.iter().all(|p| !lay.occupied(p.outside())));
        }
    }

    #[test]
    fn aquilo_heated_chemical_cells_cover_all_freezing_entities_without_blocking_ports() {
        let data = crate::rules::gamedata::bundled_space_age();
        for (recipe, machine, pole) in [
            ("advanced-oil-processing", "oil-refinery", "medium-electric-pole"),
            ("heavy-oil-cracking", "chemical-plant", "medium-electric-pole"),
            ("light-oil-cracking", "chemical-plant", "medium-electric-pole"),
            ("solid-fuel-from-ammonia", "chemical-plant", "medium-electric-pole"),
            ("ammoniacal-solution-separation", "chemical-plant", "small-electric-pole"),
            ("lithium", "chemical-plant", "small-electric-pole"),
            ("plastic-bar", "chemical-plant", "small-electric-pole"),
        ] {
            let Some(r) = data.recipes.get(recipe) else { continue };
            let spec = ChemicalCell {
                recipe: recipe.into(), machine: machine.into(),
                inputs: r.ingredients.iter().map(|a| (a.name.clone(), a.amount)).collect(),
                outputs: r.products.iter().map(|a| (a.name.clone(), a.amount)).collect(),
                belt: "express-transport-belt".into(), inserter: "fast-inserter".into(),
                pole: pole.into(), modules: vec![],
            };
            let lay = build_heated(&spec, &data).unwrap_or_else(|e| panic!("heated {recipe}: {e}"));
            assert!(lay.collisions().is_empty(), "{recipe}: {:?}", lay.collisions());
            assert!(check_power(&lay, &data, &[]).ok(), "{recipe}");
            assert!(check_sa_fluids(&lay.entities, &data, true).issues.is_empty(), "{recipe}");
            assert!(lay.ports.iter().all(|p| !lay.occupied(p.outside())), "{recipe}");
            let (_, min_y, _, _) = lay.bbox();
            assert!(
                lay.ports.iter().filter(|p| !p.external).all(|p| p.y == min_y),
                "{recipe}: bus port shifted off north edge min_y={min_y}: {:?}",
                lay.ports
            );
            assert_eq!(lay.info["unheated"], serde_json::json!(0), "{recipe}");
            assert_eq!(lay.info["heat_components"], serde_json::json!(1), "{recipe}");
            assert!(lay.info["heat_pipes"].as_u64().unwrap_or(0) > 0, "{recipe}");
        }
    }

    #[test]
    fn gated_cracking_cells_wire_tank_pump_and_keep_ports_isolated() {
        let data = crate::rules::gamedata::bundled_space_age();
        for (recipe, fluid) in [
            ("heavy-oil-cracking", "heavy-oil"),
            ("light-oil-cracking", "light-oil"),
        ] {
            let r = &data.recipes[recipe];
            let spec = ChemicalCell {
                recipe: recipe.into(), machine: "chemical-plant".into(),
                inputs: r.ingredients.iter().map(|a| (a.name.clone(), a.amount)).collect(),
                outputs: r.products.iter().map(|a| (a.name.clone(), a.amount)).collect(),
                belt: "fast-transport-belt".into(), inserter: "fast-inserter".into(),
                pole: "small-electric-pole".into(), modules: vec![],
            };
            let gate = FluidGate { fluid: fluid.into(), threshold: DEFAULT_CRACK_GATE_THRESHOLD };
            for aquilo_heat in [false, true] {
                let lay = build_gated(&spec, &data, &gate, aquilo_heat)
                    .unwrap_or_else(|e| panic!("{recipe} heated={aquilo_heat}: {e}"));
                assert!(lay.collisions().is_empty(), "{recipe}: {:?}", lay.collisions());
                assert!(check_power(&lay, &data, &[]).ok(), "{recipe}");
                assert!(check_sa_fluids(&lay.entities, &data, true).issues.is_empty(), "{recipe}");
                assert_eq!(lay.ports.len(), 3, "{recipe}");
                assert!(lay.ports.iter().all(|p| p.external && !lay.occupied(p.outside())));
                let tank = lay.entities.iter().find(|e| e.name == TANK).expect("storage-tank");
                let pump = lay.entities.iter().find(|e| e.name == PUMP).expect("pump");
                assert_eq!(pump.d, W);
                assert_eq!(
                    pump.gate.as_ref(),
                    Some(&(tank.x + 1, tank.y + 1, fluid.to_string(), DEFAULT_CRACK_GATE_THRESHOLD))
                );
                let in_port = lay.ports.iter().find(|p| p.name == format!("in:{fluid}")).unwrap();
                assert_eq!(in_port.tile(), (tank.x, tank.y - 1));
                assert_eq!(in_port.d, S);
                if aquilo_heat {
                    assert_eq!(lay.info["unheated"], serde_json::json!(0), "{recipe}");
                    assert_eq!(lay.info["heat_components"], serde_json::json!(1), "{recipe}");
                }
            }
            // Beacon placement must not collide with the tank.
            let beaconed = build_with_options(
                &spec, &data, &["speed-module".into(), "speed-module".into()], false, Some(&gate),
            ).unwrap_or_else(|e| panic!("beaconed {recipe}: {e}"));
            assert!(beaconed.collisions().is_empty());
            assert!(check_power(&beaconed, &data, &[]).ok());
            assert!(check_sa_fluids(&beaconed.entities, &data, true).issues.is_empty());
        }
    }
}
