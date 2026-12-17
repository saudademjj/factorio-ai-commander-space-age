//! Read-only search over charted chunks and compiled production goals.
use crate::core::{Error, Json, Result, Tile};
use crate::geometry::solver::{solve_cargo, SolveRequest};
use crate::logistics::fluid::{WELL_FULL, WELL_RATE};
use crate::rules::GameData;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

type Rates = BTreeMap<String, f64>;
fn dist(a: Tile, b: Tile) -> i64 {
    (a.0 - b.0).abs() + (a.1 - b.1).abs()
}
// The same Manhattan diameter for both historic and proposed endpoints.
fn span(v: &[Tile]) -> i64 {
    v.iter()
        .flat_map(|&a| v.iter().map(move |&b| dist(a, b)))
        .max()
        .unwrap_or(0)
}
fn number(v: &Json) -> i64 {
    v.as_i64().unwrap_or_default()
}
fn rows(v: &Json) -> &[Json] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn error(s: &str) -> Error {
    Error::Value(s.into())
}
#[derive(Default, Clone, Copy)]
struct Cell {
    wet: i64,
    cliff: i64,
    clear: i64,
    ore: i64,
}
#[derive(Clone)]
struct Patch {
    name: String,
    at: Tile,
    capacity: f64,
    sites: Vec<Tile>,
}
#[derive(Default)]
struct Map {
    cells: BTreeMap<Tile, Cell>,
    patches: Vec<Patch>,
    shore: Vec<Tile>,
}
impl Map {
    fn read(chunks: &[Json]) -> Result<Self> {
        let mut out = Self::default();
        let mut ores: BTreeMap<String, BTreeMap<Tile, i64>> = BTreeMap::new();
        for c in chunks {
            let (x, y) = (
                c["x"].as_i64().ok_or_else(|| error("缺少区块 x"))?,
                c["y"].as_i64().ok_or_else(|| error("缺少区块 y"))?,
            );
            if x % 32 != 0 || y % 32 != 0 || out.cells.contains_key(&(x, y)) {
                return Err(error("区块重复或未对齐"));
            }
            let tile = |n: i64| (x + n % 32, y + n / 32);
            let cell = Cell {
                wet: rows(&c["water"]).len() as i64,
                cliff: rows(&c["cliff"]).len() as i64,
                clear: rows(&c["blocked"]).len() as i64,
                ore: rows(&c["ore"]).len() as i64,
            };
            if cell.wet > 0 && cell.wet < 1024 {
                let water: BTreeSet<_> = rows(&c["water"]).iter().map(number).collect();
                for n in (0..1024).step_by(4) {
                    if !water.contains(&n)
                        && [n - 32, n + 32, n - 1, n + 1]
                            .iter()
                            .any(|b| water.contains(b) && dist(tile(n), tile(*b)) == 1)
                    {
                        out.shore.push(tile(n));
                        break;
                    }
                }
            }
            for e in rows(&c["ore"]) {
                let name = e[1].as_str().ok_or_else(|| error("资源名称缺失"))?;
                ores.entry(name.into())
                    .or_default()
                    .insert(tile(number(&e[0])), number(&e[2]));
            }
            out.cells.insert((x, y), cell);
        }
        for (name, mut left) in ores {
            let oil = name == "crude-oil";
            let radius = if oil { 32 } else { 2 };
            while let Some((first, amount)) = left.pop_first() {
                let mut v = vec![first];
                let mut sum = amount;
                let mut i = 0;
                while i < v.len() {
                    let (x, y) = v[i];
                    for dx in -radius..=radius {
                        for dy in -radius..=radius {
                            let p = (x + dx, y + dy);
                            if let Some(q) = left.remove(&p) {
                                sum += q;
                                v.push(p);
                            }
                        }
                    }
                    i += 1;
                }
                let n = v.len() as i64;
                let mean = (
                    v.iter().map(|p| p.0).sum::<i64>() / n,
                    v.iter().map(|p| p.1).sum::<i64>() / n,
                );
                let at = *v.iter().min_by_key(|p| dist(**p, mean)).unwrap();
                let capacity = if oil {
                    sum as f64 * WELL_RATE / WELL_FULL
                } else {
                    (n / 9) as f64 * 0.5
                };
                if capacity > 0. {
                    out.patches.push(Patch {
                        name: name.clone(),
                        at,
                        capacity,
                        sites: v,
                    });
                }
            }
        }
        Ok(out)
    }
    fn lot(&self, at: Tile, width: i64, height: i64) -> Option<Lot> {
        let mut cost = Cell::default();
        for x in (0..width).step_by(32) {
            for y in (0..height).step_by(32) {
                let c = self.cells.get(&(at.0 + x, at.1 + y))?;
                cost.wet += c.wet;
                cost.cliff += c.cliff;
                cost.clear += c.clear;
                cost.ore += c.ore;
            }
        }
        Some(Lot {
            at,
            width,
            height,
            cost,
        })
    }
}
#[derive(Clone, Copy)]
struct Lot {
    at: Tile,
    width: i64,
    height: i64,
    cost: Cell,
}
impl Lot {
    fn overlaps(&self, b: &Self) -> bool {
        self.at.0 < b.at.0 + b.width
            && b.at.0 < self.at.0 + self.width
            && self.at.1 < b.at.1 + b.height
            && b.at.1 < self.at.1 + self.height
    }
    fn work(&self) -> i64 {
        self.cost.wet * 3 + self.cost.cliff * 12 + self.cost.clear + self.cost.ore * 2
    }
}
struct Feed {
    id: String,
    offset: i64,
    rates: Rates,
    power: bool,
}
#[derive(Default)]
struct Group {
    width: i64,
    feeds: Vec<Feed>,
}
struct Demand {
    groups: Vec<Group>,
    power: Vec<Feed>,
    rates: Rates,
    stages: Vec<Json>,
    baseline: Vec<Json>,
    oil: f64,
}

fn demand(d: &Json, data: &GameData, max_width: i64) -> Result<Demand> {
    let mut stages = vec![];
    let mut groups = vec![Group::default()];
    let mut power = vec![];
    let mut rates = Rates::new();
    let mut baseline = vec![];
    let mut width = 0;
    let mut kw = 0.;
    let mut modules = BTreeMap::new();
    for district in d["district_data"]
        .as_object()
        .ok_or_else(|| error("缺少工业区"))?
        .values()
    {
        let b = &district["bus_state"];
        for m in rows(&b["modules"]) {
            modules.insert(
                m["id"].as_str().unwrap_or_default(),
                (
                    number(&m["width"]) + number(&b["slot_gap"]),
                    number(&m["x"]),
                ),
            );
        }
    }
    let plans = d["plans"].as_object().ok_or_else(|| error("缺少计划"))?;
    let mut ordered: Vec<_> = plans
        .iter()
        .filter(|(_, p)| p["status"] != "abandoned")
        .collect();
    ordered.sort_by_key(|(id, _)| {
        id.trim_start_matches('p')
            .parse::<u64>()
            .unwrap_or(u64::MAX)
    });
    let mut destinations = BTreeMap::new();
    for (pid, p) in ordered {
        let plan = &p["plan"];
        kw += plan["power_kw"].as_f64().unwrap_or_default();
        for s in rows(&plan["steps"]) {
            let id = s["id"].as_str().ok_or_else(|| error("缺少计划步骤编号"))?;
            let (w, x) = modules
                .get(format!("{pid}:{id}").as_str())
                .copied()
                .unwrap_or_default();
            if groups.last().unwrap().width != 0 && groups.last().unwrap().width + w > max_width {
                groups.push(Group::default());
            }
            let g = groups.last_mut().unwrap();
            let offset = g.width;
            width += w;
            g.width += w;
            let is_power = s["kind"] == "power";
            if is_power {
                *rates.entry("water".into()).or_default() +=
                    number(&s["params"]["boilers"]) as f64 * data.power.steam_per_boiler();
            }
            for port in rows(&s["params"]["_ports"]) {
                if port["kind"] != "in" {
                    continue;
                }
                let key = format!("{pid}:{id}:{}", port["port"].as_str().unwrap_or_default());
                let dest = (number(&port["at"][0]), number(&port["at"][1]));
                destinations.insert(key.clone(), dest);
                let mut solids = Rates::new();
                for item in rows(&port["items"]).iter().filter_map(Json::as_str) {
                    let q = port["split"][item]
                        .as_f64()
                        .or_else(|| port["rate"].as_f64())
                        .unwrap_or_default();
                    if matches!(item, "water" | "crude-oil") {
                        *rates.entry(item.into()).or_default() += q;
                    }
                    if matches!(item, "copper-ore" | "iron-ore" | "stone" | "coal") {
                        solids.insert(item.into(), q);
                    }
                }
                if solids.is_empty()
                    || d["spatial"]["corridors"]
                        .get(format!("cor:belt:{key}"))
                        .is_none()
                {
                    continue;
                }
                for (name, v) in &solids {
                    *rates.entry(name.clone()).or_default() += v;
                }
                let f = Feed {
                    id: key,
                    offset: offset + (dest.0 - x).clamp(0, w),
                    rates: solids,
                    power: is_power,
                };
                if is_power {
                    power.push(f)
                } else {
                    g.feeds.push(f)
                }
            }
        }
        stages.push(json!({"plan":pid,"product":p["product"],"rate":p["rate"],"bus_tiles":width,"process_kw":kw,"rates":rates}));
    }
    let mut mines: BTreeMap<&str, Vec<Tile>> = BTreeMap::new();
    if let Some(assets) = d["assets"]["assets"].as_object() {
        for a in assets.values().filter(|a| {
            a["name"]
                .as_str()
                .is_some_and(|n| n.ends_with("mining-drill"))
        }) {
            let key = a["module_id"].as_str().unwrap_or_default();
            mines.entry(key).or_default().push((
                number(&a["x"]) + number(&a["w"]) / 2,
                number(&a["y"]) + number(&a["h"]) / 2,
            ));
        }
    }
    for (key, c) in d["spatial"]["corridors"]
        .as_object()
        .ok_or_else(|| error("缺少走廊"))?
    {
        let Some(id) = key.strip_prefix("cor:belt:") else {
            continue;
        };
        let parent = id.split(":ext:").next().unwrap();
        if plans
            .get(id.split(':').next().unwrap())
            .is_some_and(|p| p["status"] == "abandoned")
        {
            continue;
        }
        let mut ends = vec![];
        let mut actual = 0;
        for b in rows(&c["boxes"]) {
            let a = (number(&b["x0"]), number(&b["y0"]));
            let z = (number(&b["x1"]) - 1, number(&b["y1"]) - 1);
            actual += (z.0 - a.0).max(z.1 - a.1) + 1;
            ends.extend([a, z]);
        }
        // The ledger stores unordered segments. Use their outer endpoints for extensions.
        let dest = *destinations
            .get(parent)
            .ok_or_else(|| error("找不到供料口"))?;
        let mut terminals = mines.get(id).cloned().unwrap_or_default();
        let inferred = terminals.is_empty();
        let src = ends
            .iter()
            .copied()
            .max_by_key(|&t| dist(t, dest))
            .ok_or_else(|| error("供料走廊为空"))?;
        let target = if parent == id {
            dest
        } else {
            *ends.iter().max_by_key(|t| dist(src, **t)).unwrap()
        };
        if inferred {
            terminals.push(src);
        }
        terminals.push(target);
        baseline.push(json!({"id":id,"terminals":terminals,"inferred":inferred,"actual":actual,"estimate":span(&terminals)}));
    }
    let oil = rates.get("crude-oil").copied().unwrap_or_default();
    Ok(Demand {
        groups,
        power,
        rates,
        stages,
        baseline,
        oil,
    })
}

fn near(m: &Map, name: &str, t: Tile) -> i64 {
    m.patches
        .iter()
        .filter(|p| p.name == name)
        .map(|p| dist(t, p.at))
        .min()
        .unwrap_or(10000)
}
fn candidates(m: &Map, d: &Demand) -> Vec<Vec<Lot>> {
    let mut beam = vec![(0, Vec::<Lot>::new())];
    for (i, g) in d.groups.iter().enumerate() {
        let width = (g.width + 16 + 31) / 32 * 32;
        let mut lots = Vec::new();
        for &pt in m.cells.keys() {
            let Some(l) = m.lot(pt, width, 96) else {
                continue;
            };
            let links = g
                .feeds
                .iter()
                .map(|f| {
                    f.rates
                        .iter()
                        .map(|(n, q)| {
                            near(m, n, (pt.0 + f.offset + 12, pt.1 + 36)) * (q.ceil() as i64)
                        })
                        .sum::<i64>()
                })
                .sum::<i64>();
            let startup = if i == 0 { dist(pt, (0, 0)) * 2 } else { 0 };
            lots.push((l.work() + links + startup, l));
        }
        lots.sort_by_key(|v| v.0);
        let mut next = vec![];
        for (score, used) in beam {
            for &(price, l) in lots
                .iter()
                .filter(|(_, l)| used.iter().all(|a| !a.overlaps(l)))
                .take(64)
            {
                let mut choices = used.clone();
                choices.push(l);
                next.push((score + price, choices));
            }
        }
        next.sort_by_key(|v| v.0);
        let mut count = BTreeMap::new();
        beam = next
            .into_iter()
            .filter(|(_, v)| {
                let n = count.entry(v[0].at).or_insert(0);
                *n += 1;
                *n <= 32
            })
            .take(384)
            .collect();
    }
    beam.into_iter().map(|(_, v)| v).collect()
}

// Rank oil and water access once. Each bus candidate adds its own trunk distance.
fn refineries(m: &Map, oil: f64) -> Vec<(Lot, i64, Vec<usize>, f64)> {
    let mut out = vec![];
    if oil <= 0. {
        return out;
    }
    for &at in m.cells.keys() {
        let Some(l) = m.lot(at, 96, 64) else { continue };
        let center = (at.0 + 48, at.1 + 32);
        let mut fields: Vec<_> = m
            .patches
            .iter()
            .enumerate()
            .filter(|(_, p)| p.name == "crude-oil")
            .collect();
        fields.sort_by_key(|(_, p)| dist(p.at, center));
        let Some(mut cost) = m.shore.iter().map(|&p| dist(p, center)).min() else {
            continue;
        };
        let mut need = oil;
        let mut selected = vec![];
        for (i, p) in fields {
            cost += dist(center, p.at);
            selected.push(i);
            need -= p.capacity;
            if need <= 0. {
                break;
            }
        }
        out.push((l, cost, selected, need));
    }
    out
}

fn evaluate(
    m: &Map,
    d: &Demand,
    mut lots: Vec<Lot>,
    sites: &[(Lot, i64, Vec<usize>, f64)],
) -> Option<Json> {
    let origin = (lots[0].at.0 + 12, lots[0].at.1 + 36);
    let mut route = vec![];
    let mut plants = vec![];
    let mut missing = Rates::new();
    let mut left: Vec<_> = m.patches.iter().map(|p| p.capacity).collect();
    let mut total = 0;
    let mut flow = 0.;
    let mut first = 0;
    let first_plan = d.stages.first()?.get("plan")?.as_str()?;
    let mut wire = 0;
    let mut jobs = vec![];
    for (l, g) in lots.iter().zip(&d.groups) {
        for f in &g.feeds {
            jobs.push((f, (l.at.0 + 12 + f.offset, l.at.1 + 36)));
        }
    }
    for f in &d.power {
        let (score, plant, pt) = m
            .shore
            .iter()
            .filter_map(|&pt| {
                let base = (pt.0.div_euclid(32) * 32, pt.1.div_euclid(32) * 32);
                let l = m.lot(base, 64, 32)?;
                if lots.iter().any(|b| l.overlaps(b)) {
                    return None;
                }
                let price = near(m, "coal", pt) * 5 + dist(pt, origin) / 7 + l.work() / 16;
                Some((price, l, pt))
            })
            .min_by_key(|v| v.0)?;
        wire += (dist(pt, origin) + 6) / 7;
        plants.push(json!({"feed":f.id,"water_edge":pt,"score":score}));
        lots.push(plant);
        jobs.push((f, pt));
    }
    for (f, target) in jobs {
        let mut ends = vec![target];
        let mut supplies = vec![];
        let mut unserved = Rates::new();
        for (name, &need) in &f.rates {
            let mut ranked: Vec<_> = m
                .patches
                .iter()
                .enumerate()
                .filter(|(i, p)| p.name == *name && left[*i] > 0.)
                .collect();
            ranked.sort_by_key(|(i, p)| (left[*i] + 1e-6 < need, dist(target, p.at)));
            let mut rest = need;
            for (i, p) in ranked {
                let q = rest.min(left[i]);
                left[i] -= q;
                rest -= q;
                ends.push(p.at);
                flow += q * dist(target, p.at) as f64;
                supplies.push(json!({"resource":name,"patch":p.at,"rate":q}));
                if rest <= 1e-6 {
                    break;
                }
            }
            if rest > 1e-6 {
                unserved.insert(name.clone(), rest);
                *missing.entry(name.clone()).or_default() += rest;
            }
        }
        let length = span(&ends);
        total += length;
        if f.id.split(':').next() == Some(first_plan) {
            first += length;
        }
        route.push(
            json!({"feed":f.id,"power":f.power,"to":target,"sources":supplies,"unserved":unserved,"estimate":length}),
        );
    }
    let mut oil = vec![];
    let mut pipe = 0;
    let mut refinery = None;
    if d.oil > 0. {
        let trunk = |l: &Lot| dist((l.at.0 + 48, l.at.1 + 32), origin);
        let (l, cost, selected, need) = sites
            .iter()
            .filter(|(l, ..)| lots.iter().all(|b| !b.overlaps(l)))
            .min_by_key(|(l, cost, ..)| trunk(l) + cost + l.work())?;
        refinery = Some(l.at);
        pipe = cost + trunk(l);
        for &i in selected {
            let p = &m.patches[i];
            oil.push(json!({"at":p.at,"wells":p.sites,"rate":p.capacity}));
        }
        lots.push(*l);
        if *need > 0. {
            missing.insert("crude-oil".into(), *need);
        }
    }
    let terrain = lots.iter().map(Lot::work).sum::<i64>();
    let startup = first as f64 * 1.5 / 1.25 + dist(origin, (0, 0)) as f64 / 8.9;
    let work = lots.iter().map(|l| l.cost.wet).sum::<i64>();
    let cliffs = lots.iter().map(|l| l.cost.cliff).sum::<i64>();
    let extra = lots[..d.groups.len()]
        .iter()
        .zip(&d.groups)
        .map(|(l, g)| l.width - g.width - 16)
        .sum::<i64>();
    let deficit = missing.values().sum::<f64>();
    let score =
        flow + terrain as f64 + startup + (wire + pipe + total + extra) as f64 + 100000. * deficit;
    let bounds: Vec<_> = lots
        .iter()
        .map(|l| [l.at.0, l.at.1, l.width, l.height])
        .collect();
    Some(
        json!({"origin":origin,"score":score,"feasible":missing.is_empty(),"shortfall":missing,
     "estimate":total,"districts":d.groups.len(),"fields":oil,"refinery":refinery,"power_sites":plants,"allocations":route,"lots":bounds,
     "components":{"flow_distance":flow,"terrain":terrain,"landfill":work,"cliffs":cliffs,"unused_width":extra,"startup_seconds":startup,
      "wire_poles":wire,"pipe_distance":pipe,"deficit_penalty":100000.*deficit}}),
    )
}
fn clears_gate(v: &Json, reference: i64) -> bool {
    v["feasible"] == true
        && reference > 0
        && v["estimate"]
            .as_i64()
            .is_some_and(|n| n > 0 && n * 5 < reference * 4)
}

pub fn analyze(ledger: &Json, chunks: &[Json], data: &GameData) -> Result<Json> {
    let map = Map::read(chunks)?;
    let d = demand(ledger, data, 352)?;
    let sites = refineries(&map, d.oil);
    // Re-solve cumulative item targets independently of the installed module capacities.
    let mut targets = indexmap::IndexMap::new();
    let mut projections = vec![];
    for stage in &d.stages {
        let name = stage["product"].as_str().unwrap_or_default();
        let rate = stage["rate"].as_f64().unwrap_or_default();
        if rate <= 0. || !data.recipes.contains_key(name) {
            continue;
        }
        *targets.entry(name.to_owned()).or_insert(0.) += rate;
        let mut req = SolveRequest::new(name, rate);
        req.surface = Some("nauvis".into());
        req.use_sa_machines = false;
        req.recipe_overrides
            .insert("rocket-fuel".into(), "rocket-fuel".into());
        req.exclude_recipes = [
            "solid-fuel-from-ammonia",
            "ammoniacal-solution-separation",
            "ammonia-rocket-fuel",
        ]
        .map(str::to_owned)
        .into();
        let solved = solve_cargo(&req, &targets, data)?;
        projections.push(json!({"through":stage["plan"],"goals":targets,"raw":solved.raw_inputs,"fuel":solved.fuel,"kw":solved.power_kw,"machines":solved.total_machines}));
    }
    let mut ranked: Vec<_> = candidates(&map, &d)
        .into_iter()
        .filter_map(|v| evaluate(&map, &d, v, &sites))
        .collect();
    for width in [256, 480, 640] {
        let alternative = demand(ledger, data, width)?;
        ranked.extend(
            candidates(&map, &alternative)
                .into_iter()
                .filter_map(|v| evaluate(&map, &alternative, v, &sites)),
        );
    }
    ranked.sort_by(|a, b| {
        a["score"]
            .as_f64()
            .unwrap()
            .total_cmp(&b["score"].as_f64().unwrap())
    });
    let mut seen = BTreeSet::new();
    ranked.retain(|v| seen.insert(v["origin"].to_string()));
    ranked.truncate(3);
    let actual = d.baseline.iter().map(|v| number(&v["actual"])).sum::<i64>();
    let reference = d
        .baseline
        .iter()
        .map(|v| number(&v["estimate"]))
        .sum::<i64>();
    let pass = ranked.first().is_some_and(|v| clears_gate(v, reference));
    let patches: Vec<_> = map
        .patches
        .iter()
        .map(|p| json!({"at":p.at,"name":p.name,"tiles":p.sites.len(),"capacity":p.capacity}))
        .collect();
    Ok(
        json!({"lp":projections,"surveyed_chunks":map.cells.len(),"patches":patches,"stages":d.stages,"required":d.rates,"baseline":d.baseline,"actual":actual,"reference":reference,"top":ranked,"pass":pass}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incomplete_or_twenty_percent_is_not_a_pass() {
        assert!(!clears_gate(&json!({"feasible":false,"estimate":65}), 100));
        assert!(!clears_gate(&json!({"feasible":true,"estimate":80}), 100));
        assert!(clears_gate(&json!({"feasible":true,"estimate":79}), 100));
    }
    #[test]
    fn unknown_is_not_empty_land() {
        let map = Map::read(&[json!({"x":-32,"y":0,"ore":[[1,"crude-oil",300000]],"water":[2]})])
            .unwrap();
        assert_eq!(map.patches[0].capacity, 10.);
        assert!(map.lot((-32, 0), 64, 32).is_none());
        assert_eq!(map.lot((-32, 0), 32, 32).unwrap().cost.wet, 1);
    }
    #[test]
    fn abandoned_routes_never_enter_reference() {
        let d = json!({"plans":{"p1":{"status":"abandoned"},"p2":{"status":"done","plan":{"steps":[{"id":"s1","params":{"_ports":[{"kind":"in","port":"in","items":["coal"],"at":[3,5],"rate":2.0}]}}]}}},"district_data":{},"spatial":{"corridors":{"cor:belt:p1:x:in":{"boxes":[]},"cor:belt:p2:s1:in":{"boxes":[{"x0":1,"x1":4,"y0":2,"y1":3}]}}}});
        let r = demand(&d, &crate::rules::gamedata::bundled_space_age(), 352).unwrap();
        assert_eq!(r.baseline.len(), 1);
        assert_eq!(r.baseline[0]["estimate"], 5);
        assert_eq!(r.rates["coal"], 2.);
    }
}
