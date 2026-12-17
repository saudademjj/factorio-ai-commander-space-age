use super::belt_router::FxSet;
use super::pipe_router::{pipe_err, PipeRouter};
use crate::core::{BoxI, Result};
use crate::geometry::templates::base::{add, opposite, Entity, Tile, E, N, S, W};
use crate::geometry::templates::fluids::{
    check_sa_fluids, fluid_boxes, is_sa_fluid_entity, neighbours, ptg_pairs, ptg_spans,
    role_fluid, sa_fluid_boxes, EXTENT_MAX, PIPE, PTG, PUMP, TANK,
};
use crate::rules::GameData;
use std::collections::{HashMap, HashSet, VecDeque};

const DIRS: [i64; 4] = [N, E, S, W];

#[derive(Clone, Copy, Debug)]
pub(crate) struct Stub {
    /// The owned surface pipe placed as part of the machine module.
    pub pipe: Tile,
    /// The direction along which the route can leave the end of the stub.
    pub outward: i64,
}

#[derive(Debug)]
pub(crate) struct Network {
    pub edges: Vec<HashSet<usize>>,
    pub segments: Vec<Option<usize>>,
    pump_links: Vec<(usize, usize)>,
    extents: Vec<BoxI>,
}

pub(crate) fn network(parts: &[Entity], data: &GameData) -> Result<Network> {
    let (pairs, errors) = ptg_pairs(parts);
    if !errors.is_empty() || pairs.iter().any(|(i, j)| pairs.get(j) != Some(i)) {
        return Err(pipe_err("总管地下配对不对称".into()));
    }
    let occupied: HashSet<_> = parts.iter().flat_map(Entity::tiles).collect();
    if occupied.len() as i64 != parts.iter().map(|e| e.w * e.h).sum::<i64>() {
        return Err(pipe_err("总管路线在同一格重复布管".into()));
    }
    let mut ports = HashMap::new();
    for (i, part) in parts.iter().enumerate() {
        for port in fluid_boxes(part, data).ok_or_else(|| pipe_err("无法识别总管接口".into()))? {
            for point in port.points {
                ports.insert(point, (i, port.kind == "in"));
            }
        }
    }
    let mut edges = vec![HashSet::new(); parts.len()];
    let mut pump_sides = vec![[None, None]; parts.len()];
    for ((own, outside), (i, input)) in &ports {
        if let Some(&(j, _)) = ports.get(&(*outside, *own)) {
            edges[*i].insert(j);
            if parts[*i].name == PUMP {
                pump_sides[*i][usize::from(!*input)] = Some(j);
            }
        }
    }
    for (i, j) in pairs {
        edges[i].insert(j);
    }
    let mut segments = vec![None; parts.len()];
    let mut extents = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        if part.name == PUMP || segments[i].is_some() {
            continue;
        }
        let group = extents.len();
        let mut bounds = BoxI::new(part.x, part.y, part.x + part.w, part.y + part.h);
        let mut pending = VecDeque::from([i]);
        segments[i] = Some(group);
        while let Some(index) = pending.pop_front() {
            let e = &parts[index];
            bounds.x0 = bounds.x0.min(e.x);
            bounds.y0 = bounds.y0.min(e.y);
            bounds.x1 = bounds.x1.max(e.x + e.w);
            bounds.y1 = bounds.y1.max(e.y + e.h);
            for &adjacent in &edges[index] {
                if parts[adjacent].name != PUMP && segments[adjacent].is_none() {
                    segments[adjacent] = Some(group);
                    pending.push_back(adjacent);
                }
            }
        }
        extents.push(bounds);
    }
    let mut pump_links = Vec::new();
    for (i, part) in parts.iter().enumerate().filter(|(_, e)| e.name == PUMP) {
        let [Some(input), Some(output)] = pump_sides[i].map(|side| side.and_then(|j| segments[j])) else {
            return Err(pipe_err(format!("泵 {:?} 两端没有独立管道", part.tile())));
        };
        if input == output {
            return Err(pipe_err(format!("泵 {:?} 两端属于同一管段", part.tile())));
        }
        pump_links.push((input, output));
    }
    Ok(Network { edges, segments, pump_links, extents })
}

impl Network {
    fn reachable(&self, root: usize) -> HashSet<usize> {
        let mut groups = HashSet::from([root]);
        let mut pending = VecDeque::from([root]);
        while let Some(group) = pending.pop_front() {
            for &(_, next) in self.pump_links.iter().filter(|&&(from, _)| from == group) {
                if groups.insert(next) {
                    pending.push_back(next);
                }
            }
        }
        groups
    }
}

fn joined(parts: &[Entity], data: &GameData, supply: Tile, enforce_extent: bool) -> Result<Network> {
    let graph = network(parts, data)?;
    let root = parts.iter().position(|e| e.tile() == supply)
        .and_then(|i| graph.segments[i]).ok_or_else(|| pipe_err("总管供料端缺失".into()))?;
    if graph.reachable(root).len() != graph.extents.len() {
        return Err(pipe_err("总管存在脱离或不能由供料端到达的管段".into()));
    }
    // Leave space for the attached machine footprints and both ends of a pump.
    if enforce_extent && graph.extents.iter().any(|b| b.width().max(b.height()) > EXTENT_MAX - 12) {
        return Err(pipe_err("总管管段过长，需要中继泵".into()));
    }
    Ok(graph)
}

fn connect_stub(
    router: &mut PipeRouter<'_>, parts: &[Entity], seed: Tile, stub: Stub,
    goals: &HashSet<Tile>, pumpable: bool, enforce_extent: bool,
) -> Result<Vec<Entity>> {
    let start = add(stub.pipe, stub.outward, 1);
    let penalties: &[f64] = if pumpable { &[0.0, 12.0, 48.0, 150.0] } else { &[0.0] };
    let mut last_error = None;
    for &penalty in penalties {
        router.set_hop_penalty(penalty);
        let mut accepted = Vec::new();
        let result = router.route_checked(start, goals, 75_000, Some(stub.outward), true, |router, branch| {
            let validate = |branch: &[Entity]| {
                let joined_parts: Vec<_> = parts.iter().chain(branch).cloned().collect();
                joined(&joined_parts, router.data, seed, enforce_extent)
            };
            let error = match validate(branch) {
                Ok(_) => {
                    accepted = branch.to_vec();
                    return Ok(());
                }
                Err(error) => error,
            };
            if pumpable {
                for allowance in [220, 180, 140, 100, 65, 40, 24, 12] {
                    let Ok(pumped) = router.with_pumps(branch, Some(allowance), 200) else { continue };
                    if pumped.iter().any(|p| p.name == PUMP) && validate(&pumped).is_ok() {
                        accepted = pumped;
                        return Ok(());
                    }
                }
                // Extending an already-long segment sometimes needs the first
                // new relay pump right at the connection, not at the usual
                // 200-tile spacing from the branch's own supply end.
                if let Ok(pumped) = router.with_pumps_nearest(branch, 200) {
                    if pumped.iter().any(|p| p.name == PUMP) && validate(&pumped).is_ok() {
                        accepted = pumped;
                        return Ok(());
                    }
                }
            }
            Err(error)
        });
        match result {
            Ok(_) => return Ok(accepted),
            Err(error) => {
                let retry = pumpable && (error.to_string().contains("管段过长")
                    || error.to_string().contains("放泵"));
                last_error = Some(error);
                if !retry {
                    break;
                }
            }
        }
    }
    Err(pipe_err(format!(
        "{} 总管无法把管口 {:?} 接到 {:?}：{}",
        router.fluid, stub.pipe, seed,
        last_error.map(|e| e.to_string()).unwrap_or_else(|| "没有可施工的管道路线".into())
    )))
}

/// Plan one dedicated manifold without tapping other fluid equipment, even
/// equipment carrying the same fluid. Input includes verified owned stubs and
/// real-world occupancy; this only returns the new pipe entities.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn route_supplied(
    data: &GameData,
    fluid: &str,
    bounds: (i64, i64, i64, i64),
    stubs: &[Stub],
    world: &[Entity],
    unavailable: &FxSet<Tile>,
    supplies: &[Tile],
) -> Result<Vec<Entity>> {
    route_supplied_with_tanks(data, fluid, bounds, stubs, world, unavailable, supplies, &HashSet::new())
}

/// Variant of `route_supplied` that permits verified storage-tank-backed stubs
/// (e.g. circuit-gated cracking inlets) where the cell's own `storage-tank`
/// sits directly on `machine_side` with matching fluid role.
pub(crate) fn route_supplied_with_tanks(
    data: &GameData,
    fluid: &str,
    bounds: (i64, i64, i64, i64),
    stubs: &[Stub],
    world: &[Entity],
    unavailable: &FxSet<Tile>,
    supplies: &[Tile],
    tank_roots: &HashSet<Tile>,
) -> Result<Vec<Entity>> {
    if stubs.len() < 2 {
        return Err(pipe_err("独立总管至少需要两个端口".into()));
    }
    let (x0, y0, x1, y1) = bounds;
    if !(0..=1535).contains(&x1.saturating_sub(x0)) || !(0..=1535).contains(&y1.saturating_sub(y0))
        || [x0, y0, x1, y1].into_iter().any(|v| v.unsigned_abs() > 1_000_000)
    {
        return Err(pipe_err("总管寻路区域无效或太大".into()));
    }
    let owned: HashSet<_> = stubs.iter().map(|s| s.pipe).collect();
    if owned.len() != stubs.len() || stubs.iter().any(|s| !DIRS.contains(&s.outward)
        || s.pipe.0 < x0 || s.pipe.0 > x1 || s.pipe.1 < y0 || s.pipe.1 > y1)
    {
        return Err(pipe_err("独立总管端口重复、越界或方向无效".into()));
    }
    let roots: Vec<_> = world.iter().filter(|e| e.name == PIPE
        && owned.contains(&e.tile()) && role_fluid(e).as_deref() == Some(fluid)).cloned().collect();
    if roots.len() != owned.len() || roots.iter().map(Entity::tile).collect::<HashSet<_>>() != owned {
        return Err(pipe_err("独立总管缺少已核对的专用管口".into()));
    }
    // A pipe-to-ground has only one exposed surface face. Blanket adjacency
    // to its buried or lateral sides can wrongly seal the next isolated port
    // when separate refinery networks share a tight pair of neighboring rows.
    let mut protect = FxSet::default();
    for e in world.iter().filter(|e| is_sa_fluid_entity(&e.name)
        && !(e.name == PIPE && owned.contains(&e.tile())))
    {
        if e.name == PTG {
            protect.insert(add(e.tile(), e.d, 1));
        } else {
            for tile in e.tiles() {
                protect.extend(DIRS.into_iter().map(|d| add(tile, d, 1)));
            }
        }
    }
    for stub in stubs {
        let machine_side = add(stub.pipe, opposite(stub.outward), 1);
        let allow_tank = tank_roots.contains(&stub.pipe);
        for e in world.iter().filter(|e| is_sa_fluid_entity(&e.name) && !owned.contains(&e.tile())) {
            let Some(boxes) = sa_fluid_boxes(e, data) else {
                if e.tiles().any(|t| DIRS.into_iter().any(|d| add(stub.pipe, d, 1) == t)) {
                    return Err(pipe_err("专用管口贴着无法核对的流体设备".into()));
                }
                continue;
            };
            let own_tank = allow_tank && e.name == TANK && role_fluid(e).as_deref() == Some(fluid);
            if boxes.iter().flat_map(|b| &b.points).any(|&(own, outside)| outside == stub.pipe
                && (own != machine_side
                    || matches!(e.name.as_str(), PIPE | PTG | PUMP)
                    || (e.name == TANK && !own_tank)))
            {
                return Err(pipe_err("专用管口已接入其他管网".into()));
            }
        }
    }
    let blocked: FxSet<_> = unavailable.iter().copied().chain(world.iter().flat_map(Entity::tiles)).collect();
    let seed = supplies.first().copied().unwrap_or(stubs[0].pipe);
    if supplies.iter().any(|t| !owned.contains(t)) {
        return Err(pipe_err("总管供料端没有已核对的专用管口".into()));
    }
    let mut ordered: Vec<_> = stubs.iter().copied().filter(|s| s.pipe != seed).collect();
    ordered.sort_by_key(|stub| !supplies.contains(&stub.pipe));
    let mut parts = vec![roots.iter().find(|e| e.tile() == seed).unwrap().clone()];
    let mut added = Vec::<Entity>::new();
    for stub in ordered {
        let goals_from: HashSet<_> = parts.iter().filter(|e| e.name == PIPE).map(Entity::tile).collect();
        parts.push(roots.iter().find(|e| e.tile() == stub.pipe).unwrap().clone());
        let enforce_extent = !supplies.is_empty();
        // Distant co-suppliers along a long bus (> EXTENT_MAX - 12 tiles apart)
        // also need a directional relay pump from the primary supply segment so
        // every downstream consumer receives combined flow without exceeding
        // Factorio 2.0's 320-tile fluid-box extent limit.
        let pumpable = enforce_extent;
        if joined(&parts, data, seed, enforce_extent).is_ok() {
            continue;
        }
        let mut taken = blocked.clone();
        taken.extend(added.iter().flat_map(Entity::tiles));
        let goals: HashSet<_> = neighbours(&goals_from).into_iter().filter(|t| {
            x0 <= t.0 && t.0 <= x1 && y0 <= t.1 && t.1 <= y1 && !taken.contains(t) && !protect.contains(t)
        }).collect();
        let underground: Vec<_> = world.iter().chain(&added).filter(|e| e.name == PTG).cloned().collect();
        let axes = underground.iter().map(|e| (e.tile(), i64::from(e.d == N || e.d == S))).collect();
        let mut router = PipeRouter::new(data, fluid, bounds, taken, protect.clone(), &ptg_spans(&underground), axes);
        let branch = connect_stub(&mut router, &parts, seed, stub, &goals, pumpable, enforce_extent)?;
        parts.extend(branch.iter().cloned());
        added.extend(branch);
    }
    let network = joined(&parts, data, seed, !supplies.is_empty())?;
    if let Some(supply_group) = network.segments[parts.iter().position(|e| e.tile() == seed).unwrap()] {
        let reachable = network.reachable(supply_group);
        if parts.iter().zip(&network.segments).any(|(e, group)| {
            supplies.contains(&e.tile()) && !group.is_some_and(|g| reachable.contains(&g))
        }) {
            return Err(pipe_err("总管的供料口没有共同连通".into()));
        }
    }
    let previous_len = world.len();
    let all: Vec<_> = world.iter().chain(&added).cloned().collect();
    let (before, _) = ptg_pairs(world);
    let (after, _) = ptg_pairs(&all);
    if (0..previous_len).any(|i| before.get(&i) != after.get(&i)) {
        return Err(pipe_err("铺设总管会改变已有地下管道的配对".into()));
    }
    let old: HashSet<_> = check_sa_fluids(world, data, false).issues.into_iter()
        .map(|i| (i.kind, i.at)).collect();
    let issues = check_sa_fluids(&all, data, false).issues;
    if issues.into_iter().any(|i| !old.contains(&(i.kind, i.at))) {
        return Err(pipe_err("铺设总管会创建不受支持的流体网络".into()));
    }
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::templates::base::make;
    use crate::geometry::templates::fluids::fluid_role;

    fn route(
        data: &GameData, fluid: &str, bounds: (i64, i64, i64, i64), stubs: &[Stub],
        world: &[Entity], unavailable: &FxSet<Tile>,
    ) -> Result<Vec<Entity>> {
        route_supplied(data, fluid, bounds, stubs, world, unavailable, &[])
    }

    #[test]
    fn distant_sinks_use_directional_pumps_without_splitting_the_supply() {
        let data = crate::rules::gamedata::bundled_space_age();
        let fluid = "petroleum-gas";
        let stubs = [
            Stub { pipe: (0, 5), outward: E },
            Stub { pipe: (201, 0), outward: S },
            Stub { pipe: (237, 15), outward: N },
            Stub { pipe: (518, 5), outward: W },
        ];
        let supplies = [(0, 5), (201, 0)];
        let mut parts: Vec<_> = stubs.iter().map(|stub| {
            make(&data, PIPE, stub.pipe.0, stub.pipe.1, N).unwrap().role(&fluid_role(fluid))
        }).collect();
        let added = route_supplied(&data, fluid, (-14, -14, 532, 29), &stubs, &parts, &FxSet::default(), &supplies).unwrap();
        parts.extend(added);
        let graph = joined(&parts, &data, supplies[0], true).unwrap();
        assert!(!graph.pump_links.is_empty());
        assert_eq!(graph.segments[0], graph.segments[1]);
        assert_ne!(graph.segments[0], graph.segments[3]);
        let pump = parts.iter_mut().find(|part| part.name == PUMP).unwrap();
        pump.d = opposite(pump.d);
        assert!(joined(&parts, &data, supplies[0], true).is_err());
    }

    #[test]
    fn route_can_leave_a_stub_beside_the_closed_side_of_foreign_underground() {
        let data = crate::rules::gamedata::bundled_space_age();
        let pipe = |name, x, y, dir, fluid| make(&data, name, x, y, dir).unwrap().role(&fluid_role(fluid));
        let world = vec![
            pipe(PIPE, 4, 6, N, "light-oil"),
            pipe(PIPE, 8, 6, N, "light-oil"),
            pipe(PTG, 3, 5, W, "heavy-oil"),
            pipe(PTG, 7, 5, E, "heavy-oil"),
        ];
        let stubs = [Stub { pipe: (4,6), outward: N }, Stub { pipe: (8,6), outward: S }];
        // Only the north face of the isolated light-oil root can accept a
        // connection. The existing heavy-oil tunnel lies immediately west.
        let blocked = FxSet::from_iter([(3,6), (5,6), (4,7)]);
        let added = route(&data, "light-oil", (0,0,12,12), &stubs, &world, &blocked).unwrap();
        assert!(added.iter().any(|p| p.tile() == (4,5)));
        assert!(!added.iter().any(|p| p.tile() == (2,5) || p.tile() == (8,5)));
    }

    #[test]
    fn underground_manifold_fixture() {
        let data = crate::rules::gamedata::bundled_space_age();
        let fluid = "petroleum-gas";
        let stubs = [
            Stub { pipe: (0, 2), outward: E },
            Stub { pipe: (14, 2), outward: W },
            Stub { pipe: (14, 10), outward: W },
        ];
        let canary = (11, 8);
        let roots: Vec<_> = stubs.iter().map(|s| s.pipe).collect();
        let world: Vec<_> = roots.iter().copied().chain([canary])
            .map(|(x, y)| make(&data, PIPE, x, y, N).unwrap().role(&fluid_role(fluid))).collect();
        // An unbroken surface barrier, narrow enough to cross underground.
        let barrier: Vec<_> = (4..=9).flat_map(|x| (0..=12).map(move |y| (x, y))).collect();
        let unavailable = FxSet::from_iter(barrier.iter().copied());
        let added = route(&data, fluid, (0, 0, 16, 12), &stubs, &world, &unavailable).unwrap();
        assert!(added.iter().any(|e| e.name == PTG));
        assert!(added.iter().all(|e| !unavailable.contains(&e.tile())));
        let spans = ptg_spans(&added);
        assert!(spans.iter().any(|&(axis, _, lo, hi)| axis == 0 && lo < 4 && hi > 9));
        if let Some(output) = std::env::var_os("FAI_TEST_MANIFOLD_FIXTURE") {
            let specs: Vec<_> = added.iter().map(Entity::to_spec).collect();
            let tiles: Vec<_> = added.iter().map(Entity::tile).collect();
            let fixture = serde_json::json!({
                "roots": roots, "canary": canary, "barrier": barrier,
                "specs": specs, "tiles": tiles, "spans": spans
            });
            std::fs::write(output, fixture.to_string()).unwrap();
        }
    }

    #[test]
    fn basic_refinery_to_plastic_fixture() {
        use crate::geometry::templates::chemical::{self, ChemicalCell};

        let data = crate::rules::gamedata::bundled_space_age();
        let fluid = "petroleum-gas";
        let cell = |recipe: &str, machine: &str, offset: Tile| {
            let rec = &data.recipes[recipe];
            let spec = ChemicalCell {
                recipe: recipe.into(), machine: machine.into(),
                inputs: rec.ingredients.iter().map(|a| (a.name.clone(), a.amount)).collect(),
                outputs: rec.products.iter().map(|a| (a.name.clone(), a.amount)).collect(),
                belt: "transport-belt".into(), inserter: "inserter".into(),
                pole: "small-electric-pole".into(), modules: vec![],
            };
            chemical::build(&spec, &data).unwrap().moved(offset.0, offset.1)
        };
        let refinery = cell("basic-oil-processing", "oil-refinery", (8, 5));
        let plastic = cell("plastic-bar", "chemical-plant", (17, 28));
        let endpoint = |lay: &crate::geometry::templates::base::Layout, name: &str| {
            lay.ports.iter().find(|p| p.name == name).unwrap().clone()
        };
        let raw = endpoint(&refinery, "in:crude-oil").tile();
        let coal = endpoint(&plastic, "in:coal").tile();
        let output = endpoint(&plastic, "out:plastic-bar").tile();
        let source = endpoint(&refinery, "out:petroleum-gas");
        let sink = endpoint(&plastic, "in:petroleum-gas");
        let stubs = [
            Stub { pipe: source.tile(), outward: source.d },
            Stub { pipe: sink.tile(), outward: opposite(sink.d) },
        ];
        let machines: Vec<_> = refinery.entities.iter().chain(&plastic.entities)
            .filter(|e| e.role == "chemical-machine").map(Entity::center).collect();
        assert_eq!(machines.len(), 2);
        let cells: Vec<_> = refinery.entities.into_iter().chain(plastic.entities).collect();
        let added = route(&data, fluid, (0, 0, 42, 45), &stubs, &cells, &FxSet::default()).unwrap();
        assert!(!added.is_empty());
        if let Some(output_path) = std::env::var_os("FAI_TEST_CHEMICAL_FIXTURE") {
            let specs: Vec<_> = cells.iter().chain(&added).map(Entity::to_spec).collect();
            let positions: Vec<_> = stubs.iter().map(|s| s.pipe).chain(added.iter().map(Entity::tile)).collect();
            let fixture = serde_json::json!({
                "raw": raw, "coal": coal, "output": output, "machines": machines,
                "gas_positions": positions, "specs": specs
            });
            std::fs::write(output_path, fixture.to_string()).unwrap();
        }
    }

    #[test]
    fn advanced_refinery_balanced_fluid_fixture() {
        use crate::geometry::templates::chemical::{self, ChemicalCell};
        use std::collections::BTreeMap;

        let data = crate::rules::gamedata::bundled_space_age();
        let mut networks = BTreeMap::<String, Vec<Stub>>::new();
        let mut cells = Vec::new();
        let mut machines = Vec::new();
        let mut raw = None;
        let mut coal = None;
        let mut output = None;
        for (recipe, machine, offset) in [
            ("advanced-oil-processing", "oil-refinery", (22, 25)),
            ("heavy-oil-cracking", "chemical-plant", (4, 43)),
            ("light-oil-cracking", "chemical-plant", (42, 43)),
            ("plastic-bar", "chemical-plant", (56, 16)),
        ] {
            let rec = &data.recipes[recipe];
            let spec = ChemicalCell {
                recipe: recipe.into(), machine: machine.into(),
                inputs: rec.ingredients.iter().map(|a| (a.name.clone(), a.amount)).collect(),
                outputs: rec.products.iter().map(|a| (a.name.clone(), a.amount)).collect(),
                belt: "transport-belt".into(), inserter: "inserter".into(),
                pole: "small-electric-pole".into(), modules: vec![],
            };
            let cell = chemical::build(&spec, &data).unwrap().moved(offset.0, offset.1);
            for port in &cell.ports {
                match port.name.as_str() {
                    "in:crude-oil" => raw = Some(port.tile()),
                    "in:coal" => coal = Some(port.tile()),
                    "out:plastic-bar" => output = Some(port.tile()),
                    _ if port.external => {
                        let outward = if port.kind == "in" { opposite(port.d) } else { port.d };
                        networks.entry(port.items[0].clone()).or_default().push(Stub { pipe: port.tile(), outward });
                    }
                    _ => unreachable!("unexpected port {}", port.name),
                }
            }
            let m = cell.entities.iter().find(|e| e.role == "chemical-machine").unwrap();
            machines.push(serde_json::json!({"name": m.name, "recipe": recipe, "at": m.center()}));
            cells.extend(cell.entities);
        }
        let water = (35, 61);
        cells.push(make(&data, PIPE, water.0, water.1, N).unwrap().role(&fluid_role("water")));
        networks.get_mut("water").unwrap().push(Stub { pipe: water, outward: N });
        let mut failure = String::new();
        let mut solved = None;
        // Test-only fixture placement. Try deterministic channel orderings so
        // that a locally attractive path doesn't reserve the only other exit.
        let names: Vec<_> = networks.keys().cloned().collect();
        for i in 0..4 {
            for j in (0..4).filter(|j| *j != i) {
                for k in (0..4).filter(|k| *k != i && *k != j) {
                    let mut built = cells.clone();
                    let mut segments = BTreeMap::new();
                    for index in [i, j, k, 6 - i - j - k] {
                        let fluid = &names[index];
                        let ports = &networks[fluid];
                        match route(&data, fluid, (0, 0, 76, 68), ports, &built, &FxSet::default()) {
                            Ok(next) => {
                                let tiles: Vec<_> = ports.iter().map(|s| s.pipe).chain(next.iter().map(Entity::tile)).collect();
                                segments.insert(fluid.clone(), tiles);
                                built.extend(next);
                            }
                            Err(err) => {
                                failure = format!("{fluid}: {err}");
                                break;
                            }
                        }
                    }
                    if segments.len() == names.len() {
                        solved = Some((built, segments));
                        break;
                    }
                }
                if solved.is_some() { break; }
            }
            if solved.is_some() { break; }
        }
        let (built, segments) = solved.unwrap_or_else(|| panic!("routing all four fluids: {failure}"));
        assert!(segments.values().map(Vec::len).sum::<usize>() < 255);
        if let Some(output_path) = std::env::var_os("FAI_TEST_ADVANCED_OIL_FIXTURE") {
            let fixture = serde_json::json!({
                "raw": raw.unwrap(), "water": water, "coal": coal.unwrap(), "output": output.unwrap(),
                "machines": machines, "segments": segments,
                "specs": built.iter().map(Entity::to_spec).collect::<Vec<_>>()
            });
            std::fs::write(output_path, fixture.to_string()).unwrap();
        }
    }

    #[test]
    fn merges_two_sources_and_one_sink_without_touching_foreign_gas() {
        let data = crate::rules::gamedata::bundled_space_age();
        let fluid = "petroleum-gas";
        let stubs = [
            Stub { pipe: (2, 2), outward: E },
            Stub { pipe: (14, 8), outward: W },
            Stub { pipe: (20, 16), outward: W },
        ];
        let roots: Vec<_> = stubs.iter().map(|s| make(&data, PIPE, s.pipe.0, s.pipe.1, N)
            .unwrap().role(&fluid_role(fluid))).collect();
        let foreign = make(&data, PIPE, 10, 8, N).unwrap().role(&fluid_role(fluid));
        let mut world = roots.clone();
        world.push(foreign);
        let forbidden = FxSet::from_iter([(9, 4), (9, 5), (9, 6)]);
        let added = route(&data, fluid, (0, 0, 22, 18), &stubs, &world, &forbidden).unwrap();
        assert!(!added.is_empty());
        let near = neighbours(&HashSet::from([(10, 8)]));
        assert!(added.iter().all(|e| !near.contains(&e.tile()) && !forbidden.contains(&e.tile())));
        let network: Vec<_> = roots.into_iter().chain(added).collect();
        let graph = joined(&network, &data, stubs[0].pipe, false).unwrap();
        assert!(graph.segments.iter().all(|segment| *segment == graph.segments[0]));
        let cut = FxSet::from_iter([(19, 16)]);
        assert!(route(&data, fluid, (0, 0, 22, 18), &stubs, &world, &cut).is_err());
        // Foreign gas already connected on the root's non-routing side must
        // fail too, even if the new pipe never goes near the foreign pipe.
        world.push(make(&data, PIPE, 1, 2, N).unwrap().role(&fluid_role(fluid)));
        let error = route(&data, fluid, (0, 0, 22, 18), &stubs, &world, &forbidden).unwrap_err();
        assert!(error.to_string().contains("已接入其他管网"));
    }

    #[test]
    fn tank_backed_cracking_stub_routes_manifold_without_mixing_and_rejects_unmarked_tanks() {
        use crate::geometry::templates::chemical::{self, ChemicalCell, FluidGate, DEFAULT_CRACK_GATE_THRESHOLD};
        let data = crate::rules::gamedata::bundled_space_age();
        let make_cell = |recipe: &str, machine: &str, gate: Option<FluidGate>, offset: Tile| {
            let rec = &data.recipes[recipe];
            let spec = ChemicalCell {
                recipe: recipe.into(), machine: machine.into(),
                inputs: rec.ingredients.iter().map(|a| (a.name.clone(), a.amount)).collect(),
                outputs: rec.products.iter().map(|a| (a.name.clone(), a.amount)).collect(),
                belt: "fast-transport-belt".into(), inserter: "fast-inserter".into(),
                pole: "small-electric-pole".into(), modules: vec![],
            };
            match gate {
                Some(g) => chemical::build_gated(&spec, &data, &g, false).unwrap(),
                None => chemical::build(&spec, &data).unwrap(),
            }.moved(offset.0, offset.1)
        };
        let refinery = make_cell("advanced-oil-processing", "oil-refinery", None, (4, 16));
        let lube = make_cell("lubricant", "chemical-plant", None, (22, 16));
        let cracker = make_cell(
            "heavy-oil-cracking",
            "chemical-plant",
            Some(FluidGate { fluid: "heavy-oil".into(), threshold: DEFAULT_CRACK_GATE_THRESHOLD }),
            (38, 16),
        );
        let port = |lay: &crate::geometry::templates::base::Layout, name: &str| {
            lay.ports.iter().find(|p| p.name == name).unwrap().clone()
        };
        let src = port(&refinery, "out:heavy-oil");
        let dst_lube = port(&lube, "in:heavy-oil");
        let dst_crack = port(&cracker, "in:heavy-oil");
        let stubs = [
            Stub { pipe: src.tile(), outward: src.d },
            Stub { pipe: dst_lube.tile(), outward: opposite(dst_lube.d) },
            Stub { pipe: dst_crack.tile(), outward: opposite(dst_crack.d) },
        ];
        let world: Vec<_> = refinery.entities.into_iter()
            .chain(lube.entities)
            .chain(cracker.entities)
            .collect();
        // Without declaring dst_crack as a verified tank root, routing must reject it.
        assert!(route_supplied(&data, "heavy-oil", (0, 0, 64, 40), &stubs, &world, &FxSet::default(), &[src.tile()]).is_err());
        // With dst_crack declared as a verified tank root, routing succeeds cleanly with zero fluid issues.
        let tank_roots = HashSet::from([dst_crack.tile()]);
        let added = route_supplied_with_tanks(
            &data, "heavy-oil", (0, 0, 64, 40), &stubs, &world, &FxSet::default(), &[src.tile()], &tank_roots,
        ).unwrap();
        assert!(!added.is_empty());
        let combined: Vec<_> = world.into_iter().chain(added).collect();
        let rep = check_sa_fluids(&combined, &data, true);
        assert!(rep.ok(), "fluid issues: {:?}", rep.issues);
    }

    #[test]
    fn very_long_single_supply_stub_uses_multiple_relay_pumps_within_extent_limit() {
        let data = crate::rules::gamedata::bundled();
        let role = fluid_role("light-oil");
        let src = make(&data, PIPE, 10, 10, N).unwrap().role(&role);
        let sink = make(&data, PIPE, 592, 6, N).unwrap().role(&role);
        let world = vec![src.clone(), sink.clone()];
        let stubs = [
            Stub { pipe: src.tile(), outward: S },
            Stub { pipe: sink.tile(), outward: S },
        ];
        let added = route_supplied(
            &data,
            "light-oil",
            (0, 0, 600, 30),
            &stubs,
            &world,
            &FxSet::default(),
            &[src.tile()],
        )
        .unwrap();
        assert!(
            added.iter().filter(|e| e.name == PUMP).count() >= 2,
            "a 582-tile supply manifold needs at least two relay pumps"
        );
        let mut all = world;
        all.extend(added);
        let net = joined(&all, &data, src.tile(), true).unwrap();
        assert!(net.extents.iter().all(|b| b.width().max(b.height()) <= EXTENT_MAX - 12));
    }

    #[test]
    fn dense_diagonal_wall_cluster_detours_for_pumpable_relays() {
        let data = crate::rules::gamedata::bundled();
        let role = fluid_role("light-oil");
        let src = make(&data, PIPE, 10, 30, N).unwrap().role(&role);
        let sink = make(&data, PIPE, 592, 26, N).unwrap().role(&role);
        let world = vec![src.clone(), sink.clone()];
        let stubs = [
            Stub { pipe: src.tile(), outward: S },
            Stub { pipe: sink.tile(), outward: S },
        ];
        // Dense vertical occluders force repeated short underground jumps on
        // the direct line, leaving no legal relay-pump site; the router must
        // retry with tunnel penalty and take a pumpable surface detour.
        let mut blocked = FxSet::default();
        for x in (120..=460).step_by(3) {
            for y in 8..=52 {
                blocked.insert((x, y));
            }
        }
        let added = route_supplied(
            &data,
            "light-oil",
            (0, 0, 600, 60),
            &stubs,
            &world,
            &blocked,
            &[src.tile()],
        )
        .unwrap();
        assert!(added.iter().filter(|e| e.name == PUMP).count() >= 2);
        let mut all = world;
        all.extend(added);
        let net = joined(&all, &data, src.tile(), true).unwrap();
        assert!(net.extents.iter().all(|b| b.width().max(b.height()) <= EXTENT_MAX - 12));
    }

    #[test]
    fn distant_second_supply_uses_relay_pump_to_join_manifold() {
        let data = crate::rules::gamedata::bundled();
        let role = fluid_role("petroleum-gas");
        let s1 = make(&data, PIPE, 10, 10, N).unwrap().role(&role);
        let s2 = make(&data, PIPE, 325, 10, N).unwrap().role(&role);
        let sink = make(&data, PIPE, 385, 10, N).unwrap().role(&role);
        let world = vec![s1.clone(), s2.clone(), sink.clone()];
        let stubs = [
            Stub { pipe: s1.tile(), outward: N },
            Stub { pipe: s2.tile(), outward: S },
            Stub { pipe: sink.tile(), outward: S },
        ];
        let added = route_supplied(
            &data,
            "petroleum-gas",
            (0, 0, 400, 30),
            &stubs,
            &world,
            &FxSet::default(),
            &[s1.tile(), s2.tile()],
        )
        .unwrap();
        assert!(added.iter().any(|e| e.name == PUMP));
        let mut all = world;
        all.extend(added);
        let net = joined(&all, &data, s1.tile(), true).unwrap();
        assert!(net.extents.iter().all(|b| b.width().max(b.height()) <= EXTENT_MAX - 12));
    }
}
