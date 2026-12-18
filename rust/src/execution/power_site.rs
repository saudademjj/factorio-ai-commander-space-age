//! 母星蒸汽电厂。先锁定有余量的煤田，再在岸边试排整座电厂和接网线路。
use crate::core::{BoxI, Error, Json, JsonExt, Result, Tile};
use crate::geometry::templates::{
    base::{Entity, Layout},
    mining::{drill_rate, drills_for},
};
use crate::logistics::{
    base::{dist_f, pump_tile_ok, Box4},
    mining::Supplier,
    LogisticsContext,
};
use crate::world::PlanStep;
use serde_json::json;
use std::collections::{BinaryHeap, HashSet};

type Point = (f64, f64);
fn distance(a: Tile, b: Tile) -> i64 {
    (a.0 - b.0).abs() + (a.1 - b.1).abs()
}
fn safe(b: BoxI, nests: &[Point], clear: f64) -> bool {
    nests.iter().all(|&(x, y)| {
        (x - x.clamp(b.x0 as f64, b.x1 as f64)).hypot(y - y.clamp(b.y0 as f64, b.y1 as f64))
            >= clear
    })
}
const POWER_LIFE_H: f64 = 50.;
const LOCAL: f64 = 128.;

fn balanced(existing: i64, total: i64, adding: i64) -> bool {
    // A first indivisible bank can exceed half by itself. Never add to it
    // again until another field has caught up.
    existing == 0 || 2 * (existing + adding) <= total + adding
}

fn requires_backup(distance: f64, nearby: i64, total: i64, adding: i64) -> bool {
    distance > LOCAL && 2 * (nearby + adding) > total + adding
}

#[derive(Default)]
struct Load {
    drills: i64,
    boilers: i64,
}

fn load(s: &crate::world::WorldSnapshot, patch: BoxI) -> Load {
    let mut load = Load::default();
    let mut supplied = HashSet::new();
    let mut installed = std::collections::HashMap::new();
    for e in s.assets.assets.values().filter(|e| {
        e.name.ends_with("mining-drill") && patch.expanded(2).contains_tile((e.x + 1, e.y + 1))
    }) {
        load.drills += 1;
        *installed.entry(e.module_id.as_str()).or_insert(0i64) += 1;
        if let Some(owner) = e.module_id.strip_suffix(":fuel") {
            supplied.insert(owner.to_string());
        } else if e.module_id == "coal-loop" {
            supplied.insert("steam".into());
        }
    }
    // Count unfulfilled reservations as well as installed drills, including
    // unrelated mines. A depleted edge can move the scanner's bounding box.
    for p in s
        .plans
        .values()
        .filter(|p| !matches!(p.status.as_str(), "abandoned" | "cancelled"))
    {
        for st in &p.plan.steps {
            let Some(site) = st
                .params
                .get("_coal_site")
                .and_then(|v| serde_json::from_value::<BoxI>(v.clone()).ok())
            else {
                continue;
            };
            if !site.overlaps(&patch) {
                continue;
            }
            let owner = format!("{}:{}", p.plan_id, st.id);
            let built = installed
                .get(format!("{owner}:fuel").as_str())
                .copied()
                .unwrap_or(0);
            let promised = st
                .params
                .get("_coal_drills")
                .and_then(Json::as_i64)
                .unwrap_or(0);
            load.drills += (promised - built).max(0);
            supplied.insert(owner);
        }
    }
    load.boilers = s
        .assets
        .assets
        .values()
        .filter(|e| e.name == "boiler" && supplied.contains(&e.module_id))
        .count() as i64;
    load
}

fn capacity(tiles: i64, amount: f64, occupied: i64, need: i64, rate: f64) -> bool {
    tiles / 9 >= need + occupied && amount >= (need + occupied) as f64 * rate * POWER_LIFE_H * 3600.
}
pub(super) fn score(belt: i64, water: i64, poles: i64, terrain: i64, walk: i64, trips: i64) -> i64 {
    // 以铺设件数比较。步行按每秒约 9 格、每秒一件折算往返。
    belt + water + 2 * poles + 3 * terrain + 2 * walk * trips / 9
}
fn anchors(view: &Json, bus: &HashSet<Tile>) -> Vec<Point> {
    let Some(main) = view
        .list_of("networks")
        .iter()
        .filter(|n| n.i64_or("gen_ready", 0) > 0)
        .max_by_key(|n| {
            let count = n
                .list_of("poles")
                .iter()
                .filter(|p| {
                    let pos = |i: usize| p[i].as_f64().unwrap_or_default().floor() as i64;
                    bus.contains(&(pos(0), pos(1)))
                })
                .count();
            (count, n.i64_or("consumers", 0), n.list_of("poles").len())
        })
        .cloned()
    else {
        return vec![];
    };
    main.list_of("poles")
        .iter()
        .filter(|p| p[2].as_i64().unwrap_or(5) < 5)
        .filter_map(|p| Some((p[0].as_f64()?, p[1].as_f64()?)))
        .collect()
}

pub(super) struct GridLink<'a> {
    ctx: &'a LogisticsContext,
    points: Vec<Point>,
    core: Vec<Point>,
    boilers: Vec<Tile>,
    pole: String,
    nests: Vec<Point>,
    clear: f64,
}
impl<'a> GridLink<'a> {
    pub fn new(ctx: &'a LogisticsContext, origin: Tile, step: &PlanStep) -> Result<Self> {
        let view = ctx
            .bridge()
            .call("pole_networks", json!({"surface":ctx.surface()}))?;
        let bus = super::power::district_pole_anchors(ctx)
            .into_iter()
            .collect();
        let points = anchors(&view, &bus);
        let boilers = ctx
            .with_snap(|s| {
                s.assets
                    .assets
                    .values()
                    .filter(|e| e.name == "boiler")
                    .map(|e| (e.x, e.y))
                    .collect()
            })
            .unwrap_or_default();
        let main = ctx
            .with_snap(|s| s.spatial.districts.get("bus-main").map(|d| d.bounds))
            .flatten();
        let core = points
            .iter()
            .copied()
            .filter(|p| {
                let at = (p.0.floor() as i64, p.1.floor() as i64);
                bus.contains(&at) && main.is_none_or(|b| b.contains_tile(at))
            })
            .collect();
        if points.is_empty() {
            return Err(Error::Command(
                "主网没有正在发电且可接线的电杆，暂停煤电施工".into(),
            ));
        }
        let clear = ctx.s.read().unwrap().nest_clear as f64;
        let nests = if clear > 0. {
            Supplier::new(ctx.clone())?.enemy_nests(origin, 1500. + clear)
        } else {
            vec![]
        };
        let pole = step
            .params
            .get("pole")
            .and_then(Json::as_str)
            .unwrap_or("small-electric-pole")
            .to_owned();
        Ok(Self {
            ctx,
            points,
            core,
            boilers,
            pole,
            nests,
            clear,
        })
    }
    pub fn connected(&self, mut layout: Layout, mode: &str) -> Result<Option<Layout>> {
        let (a, b, c, d) = layout.bbox();
        if !safe(BoxI::new(a, b, c, d), &self.nests, self.clear) {
            return Ok(None);
        }
        let mut avoid: HashSet<_> = layout.entities.iter().flat_map(Entity::tiles).collect();
        avoid.extend(layout.ports.iter().map(|p| p.outside()));
        let center = ((a + c) / 2, (b + d) / 2);
        let added = layout
            .entities
            .iter()
            .filter(|e| e.name == "boiler")
            .count() as i64;
        let nearby = self
            .boilers
            .iter()
            .filter(|&&t| distance(center, t) <= 192)
            .count() as i64;
        let gap = self
            .core
            .iter()
            .map(|&p| dist_f(p, (center.0 as f64, center.1 as f64)))
            .fold(f64::INFINITY, f64::min);
        let dual = requires_backup(gap, nearby, self.boilers.len() as i64, added);
        let starts = if dual { &self.core } else { &self.points };
        let mut pairs = vec![];
        for p in layout.entities.iter().filter(|e| e.name == self.pole) {
            let end = (p.x as f64 + p.w as f64 / 2., p.y as f64 + p.h as f64 / 2.);
            for &start in starts {
                pairs.push((dist_f(start, end), start, end));
            }
        }
        pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
        let wire = self.ctx.data().poles[&self.pole].wire_distance.min(7.5);
        let n = layout.entities.len();
        for (dist, start, end) in pairs.iter().copied().take(5) {
            crate::core::taskctl::checkpoint()?;
            layout.entities.truncate(n);
            if dist > wire {
                let Ok(line) = self.ctx.isolated_grid_link_between(
                    start,
                    end,
                    &self.pole,
                    24,
                    &avoid,
                    Some(wire),
                    Some(wire),
                ) else {
                    continue;
                };
                if line.is_empty()
                    || line.iter().any(|e| {
                        !safe(
                            BoxI::new(e.x, e.y, e.x + e.w, e.y + e.h),
                            &self.nests,
                            self.clear,
                        )
                    })
                {
                    continue;
                }
                layout.entities.extend(line);
            }
            let mut backup = None;
            if dual {
                let mut exclude = avoid.clone();
                for e in &layout.entities[n..] {
                    for dx in -2..=2 {
                        for dy in -2..=2 {
                            exclude.insert((e.x + dx, e.y + dy));
                        }
                    }
                }
                for &(_, src, dst) in pairs
                    .iter()
                    .filter(|(_, src, dst)| dist_f(*src, start) > wire && dist_f(*dst, end) > wire)
                    .take(5)
                {
                    crate::core::taskctl::checkpoint()?;
                    let Ok(line) = self.ctx.isolated_grid_link_between(
                        src,
                        dst,
                        &self.pole,
                        40,
                        &exclude,
                        Some(wire),
                        Some(wire),
                    ) else {
                        continue;
                    };
                    if line.is_empty()
                        || line.iter().any(|e| {
                            !safe(
                                BoxI::new(e.x, e.y, e.x + e.w, e.y + e.h),
                                &self.nests,
                                self.clear,
                            )
                        })
                    {
                        continue;
                    }
                    backup = Some(src);
                    layout.entities.extend(line);
                    break;
                }
                if backup.is_none() {
                    continue;
                }
            }
            let res=self.ctx.bridge().call("check_placement",json!({"surface":self.ctx.surface(),"mode":mode,"atomic":true,"entities":self.ctx.to_specs(&layout.entities)}))?;
            let p = &res["preflight"];
            if p.i64_or("ok", 0) + p.i64_or("clearable", 0) == layout.entities.len() as i64
                && p["conflict"] == 0
            {
                layout.info.insert(
                    "grid_link".into(),
                    json!({"anchor":start,"backup":backup,"poles":layout.entities.len()-n}),
                );
                return Ok(Some(layout));
            }
        }
        Ok(None)
    }

    pub fn select(
        &self,
        origin: Tile,
        layouts: &[Layout],
        blocked: &[BoxI],
        banned: &[Box4],
        mode: &str,
        next: &mut PlanStep,
    ) -> Result<Option<Layout>> {
        let ctx = self.ctx;
        let data = ctx.data();
        let fuel = layouts[0].info["fuel_per_s"].as_f64().unwrap_or_default();
        let drill = "electric-mining-drill";
        let rate = drill_rate("coal", drill, &data)?;
        let need = drills_for("coal", fuel, drill, &data)?;
        let worker = ctx
            .perception
            .agent_center(Some(&ctx.surface()), (origin.0 as f64, origin.1 as f64));
        let worker = (worker.0.floor() as i64, worker.1.floor() as i64);
        let sup = Supplier::new(ctx.clone())?;
        ctx.ensure_chunks(
            origin.0 - 768,
            origin.1 - 768,
            origin.0 + 768,
            origin.1 + 768,
        );
        let fields = sup.clusters("coal", origin, 768)?;
        let adding = layouts[0]
            .entities
            .iter()
            .filter(|e| e.name == "boiler")
            .count() as i64;
        let total = self.boilers.len() as i64;
        let mut fallback = None;
        let mut heap = BinaryHeap::new();
        let reserved = crate::logistics::reserve::areas(ctx, None);
        let mut eligible = 0;
        for field in fields {
            let Some([a, b, c, d]) = serde_json::from_value::<[i64; 4]>(field["box"].clone()).ok()
            else {
                continue;
            };
            let patch = BoxI::new(a, b, c, d);
            let used = ctx.with_snap(|s| load(s, patch)).unwrap_or_default();
            if !balanced(used.boilers, total, adding)
                || !capacity(
                    field.i64_or("tiles", 0),
                    field["amount"].as_f64().unwrap_or(0.),
                    used.drills,
                    need,
                    rate,
                )
                || !safe(patch, &self.nests, self.clear)
            {
                continue;
            }
            fallback.get_or_insert(patch);
            eligible += 1;
            crate::core::taskctl::checkpoint()?;
            let center = ((a + c) / 2, (b + d) / 2);
            let r = 144;
            let grid = ctx.scan_grid(center.0 - r, center.1 - r, center.0 + r, center.1 + r)?;
            let mut shores = vec![];
            for x in center.0 - r + 3..center.0 + r - 3 {
                for y in center.1 - r + 3..center.1 + r - 3 {
                    if !crate::perception::scanner::is_free_ch(grid.at((x, y))) {
                        continue;
                    }
                    if [(x - 1, y), (x + 1, y), (x, y + 1), (x, y - 1)]
                        .iter()
                        .any(|&t| matches!(grid.at(t), b'W' | b'~'))
                    {
                        shores.push((x, y))
                    }
                }
            }
            for (idx, l) in layouts.iter().enumerate() {
                let pump = l
                    .entities
                    .iter()
                    .find(|e| e.name == "offshore-pump")
                    .unwrap();
                let (w, h) = l.size();
                for &water in &shores {
                    if !pump_tile_ok(&grid, water, pump.d) {
                        continue;
                    }
                    let at = (water.0 - pump.x, water.1 - pump.y);
                    let area = BoxI::new(at.0, at.1, at.0 + w, at.1 + h);
                    if patch.overlaps(&area)
                        || blocked.iter().any(|b| b.overlaps(&area.expanded(1)))
                        || !safe(area, &self.nests, self.clear)
                        || !super::placement::power_fits_at(l, at, &grid, banned, false)
                    {
                        continue;
                    }
                    let port = l.ports[0].outside();
                    let port = (at.0 + port.0, at.1 + port.1);
                    let belt = distance(port, center);
                    let wire = self
                        .points
                        .iter()
                        .map(|p| distance(at, (p.0 as i64, p.1 as i64)))
                        .min()
                        .unwrap();
                    let poles = (wire as f64 / data.poles[&self.pole].wire_distance).ceil() as i64;
                    let terrain = l
                        .entities
                        .iter()
                        .flat_map(Entity::tiles)
                        .filter(|t| matches!(grid.at((at.0 + t.0, at.1 + t.1)), b'T' | b'R'))
                        .count() as i64;
                    let trips = if mode == "character" {
                        (l.entities.len() as i64 + belt + poles + 99) / 100
                    } else {
                        0
                    };
                    let cost = score(
                        belt,
                        distance(center, water),
                        poles,
                        terrain,
                        distance(worker, at),
                        trips,
                    );
                    let overlap = reserved.iter().any(|b| b.overlaps(&area));
                    if overlap {
                        continue;
                    }
                    heap.push((overlap, cost, at, idx, [a, b, c, d]));
                    if heap.len() > 48 {
                        heap.pop();
                    }
                }
            }
            if eligible >= 6 {
                break;
            }
        }
        for (_, cost, at, i, [a, b, c, d]) in heap.into_sorted_vec() {
            if let Some(l) = self.connected(layouts[i].moved(at.0, at.1), mode)? {
                next.params
                    .insert("_coal_site".into(), json!(BoxI::new(a, b, c, d)));
                next.params.insert("_coal_drills".into(), json!(need));
                if adding > total {
                    next.warnings.push(
                        "首组锅炉单独已过半，后续组必须换煤田，远端首组要求双线接回主网".into(),
                    );
                }
                next.params.insert("_site_cost".into(), json!(cost));
                return Ok(Some(l));
            }
        }
        let site = fallback.ok_or_else(|| {
            Error::Command(
                "附近没有满足 50 小时、煤电份额与安全要求的煤田，无法为近处电厂保证燃料".into(),
            )
        })?;
        next.params.insert("_coal_site".into(), json!(site));
        next.params.insert("_coal_drills".into(), json!(need));
        next.warnings.push(format!("{eligible} 片煤田符合 50 小时及份额要求，岸边布局或主网线路预检失败，保留煤田退回总线附近搜索"));
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn power_site_budget_and_hazards() {
        assert!(capacity(180, 900000., 5, 5, 0.5));
        assert!(!capacity(180, 899999., 5, 5, 0.5));
        assert!(capacity(732, 3083273., 25, 9, 0.5));
        assert!(!capacity(732, 3083273., 26, 9, 0.5));
        assert!(!capacity(180, 500000., 16, 5, 0.5));
        assert!(!capacity(180, 80000., 5, 5, 0.5));
        assert!(!safe(BoxI::new(1, 1, 9, 9), &[(10., 9.)], 10.));
    }
    #[test]
    fn power_site_spreads_fuel_and_protects_remote_majorities() {
        assert!(balanced(0, 4, 10));
        assert!(!balanced(10, 14, 7));
        assert!(balanced(10, 27, 7));
        assert!(!balanced(10, 26, 7));
        assert!(requires_backup(400., 0, 4, 10));
        assert!(requires_backup(400., 10, 26, 7));
        assert!(!requires_backup(100., 10, 26, 7));
        assert!(!requires_backup(400., 10, 27, 7));
    }
    #[test]
    fn power_site_cost_counts_hauling() {
        let far = score(20, 32, 19, 0, 400, 0);
        let near = score(90, 100, 3, 4, 20, 0);
        assert!(far < near);
        assert!(score(20, 32, 19, 0, 400, 3) > score(90, 100, 3, 4, 20, 3));
        for v in [
            score(21, 32, 19, 0, 400, 0),
            score(20, 33, 19, 0, 400, 0),
            score(20, 32, 20, 0, 400, 0),
            score(20, 32, 19, 1, 400, 0),
        ] {
            assert!(v > far);
        }
    }
    #[test]
    fn power_site_main_grid_only() {
        let view = json!({"networks":[{"gen_ready":1,"poles":[[10.5,1.5,1],[9.5,1.5,5]]},{"gen_ready":2,"consumers":34,"poles":[[0.5,0.5,2]]}]});
        assert_eq!(
            anchors(&view, &[(10, 1)].into_iter().collect()),
            vec![(10.5, 1.5)]
        );
        assert!(anchors(
            &json!({"networks":[{"gen_ready":0,"poles":[[1.,1.,0]]}]}),
            &HashSet::new()
        )
        .is_empty());
    }
}
