//! 母星蒸汽电厂。先锁定有余量的煤田，再在岸边试排整座电厂和接网线路。
use crate::core::{BoxI, Error, Json, JsonExt, Result, Tile};
use crate::geometry::templates::{
    base::{Entity, Layout},
    mining::{drill_rate, drills_for},
};
use crate::logistics::{
    base::{dist_f, pump_tile_ok, Box4},
    mining::{Supplier, MINE_LIFE_H},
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
fn capacity(tiles: i64, amount: f64, occupied: i64, need: i64, rate: f64) -> bool {
    tiles / 9 >= need + occupied && amount >= (need + occupied) as f64 * rate * MINE_LIFE_H * 3600.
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
    pole: String,
    nests: Vec<Point>,
    clear: f64,
}
impl<'a> GridLink<'a> {
    pub fn new(ctx: &'a LogisticsContext, origin: Tile, step: &PlanStep) -> Result<Self> {
        let view = ctx
            .bridge()
            .call("pole_networks", json!({"surface":ctx.surface()}))?;
        let points = anchors(
            &view,
            &super::power::district_pole_anchors(ctx)
                .into_iter()
                .collect(),
        );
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
        let mut pairs = vec![];
        for p in layout.entities.iter().filter(|e| e.name == self.pole) {
            let end = (p.x as f64 + p.w as f64 / 2., p.y as f64 + p.h as f64 / 2.);
            for &start in &self.points {
                pairs.push((dist_f(start, end), start, end));
            }
        }
        pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
        let wire = self.ctx.data().poles[&self.pole].wire_distance.min(7.5);
        let n = layout.entities.len();
        for (dist, start, end) in pairs.into_iter().take(5) {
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
            let res=self.ctx.bridge().call("check_placement",json!({"surface":self.ctx.surface(),"mode":mode,"atomic":true,"entities":self.ctx.to_specs(&layout.entities)}))?;
            let p = &res["preflight"];
            if p.i64_or("ok", 0) + p.i64_or("clearable", 0) == layout.entities.len() as i64
                && p["conflict"] == 0
            {
                layout.info.insert(
                    "grid_link".into(),
                    json!({"anchor":start,"poles":layout.entities.len()-n}),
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
        let fields = sup.clusters("coal", origin, 768)?;
        let mut heap = BinaryHeap::new();
        let reserved=crate::logistics::reserve::areas(ctx,None);
        let mut eligible = 0;
        for field in fields {
            let Some([a, b, c, d]) = serde_json::from_value::<[i64; 4]>(field["box"].clone()).ok()
            else {
                continue;
            };
            let patch = BoxI::new(a, b, c, d);
            let occupied = ctx
                .with_snap(|s| {
                    let installed = s
                        .assets
                        .assets
                        .values()
                        .filter(|e| {
                            e.name.ends_with("mining-drill")
                                && patch.contains_tile((e.x + 1, e.y + 1))
                        })
                        .count() as i64;
                    let reserved: i64 = s
                        .plans
                        .values()
                        .filter(|p| p.status != "abandoned")
                        .flat_map(|p| &p.plan.steps)
                        .filter(|st| st.params.get("_coal_site") == Some(&json!(patch)))
                        .map(|st| {
                            st.params
                                .get("_coal_drills")
                                .and_then(Json::as_i64)
                                .unwrap_or_default()
                        })
                        .sum();
                    installed.max(reserved)
                })
                .unwrap_or_default();
            if !capacity(
                field.i64_or("tiles", 0),
                field["amount"].as_f64().unwrap_or(0.),
                occupied,
                need,
                rate,
            ) || !safe(patch, &self.nests, self.clear)
            {
                continue;
            }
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
                    let overlap=reserved.iter().any(|b|b.overlaps(&area));
                    heap.push((overlap,cost, at, idx, [a, b, c, d]));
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
                next.params.insert("_site_cost".into(), json!(cost));
                return Ok(Some(l));
            }
        }
        next.warnings.push(format!("煤水联合选址有 {eligible} 片安全且余量足够的煤田，岸边没有通过布局与主网预检的位置，退回总线附近搜索"));
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn power_site_budget_and_hazards() {
        assert!(capacity(180, 500000., 5, 5, 0.5));
        assert!(!capacity(180, 500000., 16, 5, 0.5));
        assert!(!capacity(180, 80000., 5, 5, 0.5));
        assert!(!safe(BoxI::new(1, 1, 9, 9), &[(10., 9.)], 10.));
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
