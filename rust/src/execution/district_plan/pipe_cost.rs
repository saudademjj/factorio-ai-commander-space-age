//! Price finalists in construction order. No bridge calls or writes to the live supplier.
use super::*;
use crate::geometry::{
    routers::{belt_router::FxSet, pipe_router::PipeRouter},
    templates::{
        base::{add, opposite, Entity},
        fluids::{ptg_spans, PIPE, PTG},
    },
};
use std::collections::{HashMap, HashSet};

const WATER: &str = "water";

fn water_source(
    grid: &Grid,
    points: &[Tile],
    target: Tile,
    area: BoxI,
    occupied: &[BoxI],
) -> Option<(Tile, Tile)> {
    let free = |p: Tile| {
        is_free_ch(grid.at(p)) && !occupied.iter().any(|b| b.expanded(1).contains_tile(p))
    };
    points
        .iter()
        .copied()
        .filter(|&p| free(p) && !area.contains_tile(p))
        .filter_map(|p| {
            let d = [N, E, S, W]
                .into_iter()
                .find(|&d| pump_tile_ok(grid, p, d) && free(add(p, opposite(d), 1)))?;
            let out = add(p, opposite(d), 1);
            let across =
                p.0 >= area.x0 - 12 && p.0 <= area.x1 + 12 && p.1 < target.1 && p.1 < area.y0 + 36;
            let sq = (p.0 - target.0).pow(2) + (p.1 - target.1).pow(2);
            let far = (p.0 - target.0).abs().max((p.1 - target.1).abs()) > 268;
            Some(((far, across, sq, p), out))
        })
        .min_by_key(|v| v.0)
        .map(|((_, _, _, p), out)| (p, out))
}

// Only exposed regular pipes can accept a tee. Track underground spans
// separately so a later branch cannot intercept an existing pair.
#[derive(Default)]
struct Network {
    surface: Vec<Tile>,
    parts: Vec<Entity>,
    legs: Vec<u32>,
    collector: u32,
}
impl Network {
    fn add(&mut self, path: Vec<Entity>) {
        self.legs.push(
            1 + path
                .windows(2)
                .map(|p| distance(p[0].tile(), p[1].tile()) as u32)
                .sum::<u32>(),
        );
        self.surface
            .extend(path.iter().filter(|p| p.name == PIPE).map(Entity::tile));
        self.parts.extend(path);
    }
}

struct Trial<'a> {
    data: &'a GameData,
    grid: &'a Grid,
    area: BoxI,
    occupied: &'a [BoxI],
    depth: i64,
    sockets: Vec<(Tile, String)>,
    refinery_end: i64,
    stats: std::cell::RefCell<Vec<Json>>,
}
impl Trial<'_> {
    fn route(
        &self,
        item: &str,
        start: Tile,
        goals: HashSet<Tile>,
        net: &Network,
        other: &Network,
        collector: bool,
    ) -> Option<Vec<Entity>> {
        let firsts: &[Option<i64>] = if collector || (item == CRUDE && net.parts.is_empty()) {
            &[Some(fluid::FIRST_CRUDE)]
        } else if net.parts.is_empty() {
            &[None, Some(fluid::FIRST_WATER)]
        } else {
            &fluid::TEE_FIRSTS
        };
        for (pad, budget) in fluid::ROUTE_PAD.into_iter().zip(fluid::ROUTE_BUDGET) {
            if let Some(path) = self.window(
                item,
                start,
                goals.clone(),
                net,
                other,
                collector,
                pad,
                budget,
                firsts,
            ) {
                return Some(path);
            }
        }
        None
    }
    fn window(
        &self,
        item: &str,
        start: Tile,
        mut goals: HashSet<Tile>,
        net: &Network,
        other: &Network,
        collector: bool,
        pad: i64,
        budget: u64,
        firsts: &[Option<i64>],
    ) -> Option<Vec<Entity>> {
        let clock = std::time::Instant::now();
        let grid = self.grid;
        let mut x0 = start.0;
        let mut y0 = start.1;
        let mut x1 = x0;
        let mut y1 = y0;
        for &(x, y) in &goals {
            x0 = x0.min(x);
            x1 = x1.max(x);
            y0 = y0.min(y);
            y1 = y1.max(y);
        }
        let bus_y = self.area.y0 + 36;
        if y0 < bus_y && y1 >= bus_y {
            if x0 - self.area.x0 <= self.area.x1 - x1 {
                x0 = x0.min(self.area.x0)
            } else {
                x1 = x1.max(self.area.x1)
            }
        }
        x0 = (x0 - pad).max(grid.x0);
        x1 = (x1 + pad).min(grid.x1 - 1);
        y0 = (y0 - pad).max(grid.y0);
        y1 = (y1 + pad).min(grid.y1 - 1);
        if goals.is_empty() || x0 > x1 || y0 > y1 {
            return None;
        }
        let mut blocked = FxSet::default();
        let mut barriers = FxSet::default();
        let mut near = FxSet::default();
        let mut ends = HashMap::new();
        let mut underground = Vec::new();
        for y in y0..=y1 {
            for x in x0..=x1 {
                let p = (x, y);
                let c = grid.at(p);
                if matches!(c, b'?' | b'L') {
                    barriers.insert(p);
                }
                // Reserve the north bus lanes and a module strip except at
                // sockets. A dry-run only knows the projected footprints.
                let inside = x >= self.area.x0 && x < self.area.x1;
                let bus = inside && y >= self.area.y0 && y < bus_y;
                let modules = inside
                    && x >= self.area.x0 + 12
                    && y >= bus_y
                    && y < bus_y
                        + if x < self.refinery_end {
                            15
                        } else {
                            self.depth
                        }
                    && !goals.contains(&p)
                    && ((x - start.0).abs() > 4 || y < start.1);
                if bus
                    || modules
                    || !is_free_ch(c)
                    || self.occupied.iter().any(|b| b.contains_tile(p))
                {
                    blocked.insert(p);
                }
            }
        }
        for (port, fluid) in &self.sockets {
            if *port == start {
                continue;
            }
            blocked.insert(*port);
            if fluid != item {
                for d in [N, E, S, W] {
                    near.insert(add(*port, d, 1));
                }
            }
        }
        for e in net.parts.iter().chain(&other.parts) {
            blocked.insert(e.tile());
            if e.name == PTG {
                ends.insert(e.tile(), if e.d == N || e.d == S { 1 } else { 0 });
                underground.push(e.clone());
            }
        }
        for e in &other.parts {
            if e.name == PTG {
                near.insert(add(e.tile(), e.d, 1));
            } else {
                for d in [N, E, S, W] {
                    near.insert(add(e.tile(), d, 1));
                }
            }
        }
        goals.retain(|p| !blocked.contains(p) && !near.contains(p));
        if goals.is_empty() {
            return None;
        }
        let mut router = PipeRouter::new(
            self.data,
            item,
            (x0, y0, x1, y1),
            blocked,
            near,
            &ptg_spans(&underground),
            ends,
        );
        router.set_underground_barriers(barriers);
        let path = router
            .route_with_socket(start, &goals, budget, (!collector).then_some(S), !collector)
            .and_then(|mut route| {
                if collector {
                    route.reverse();
                }
                for &first in firsts {
                    if let Ok(mut checked) = router.with_pumps(&route, first, fluid::PUMP_SPAN) {
                        if collector {
                            checked.reverse();
                        }
                        return Ok(checked);
                    }
                }
                Err(Error::Command("管道加泵失败".into()))
            });
        self.stats.borrow_mut().push(json!({"pad":pad,"budget":budget,"fluid":item,"inlet":start,"expanded":router.expanded,"time_s":clock.elapsed().as_secs_f64(),"error":path.as_ref().err().map(|e|e.to_string()),"exit":path.as_ref().ok().and_then(|p|p.last()).map(Entity::tile)}));
        path.ok()
    }
}

pub(super) fn estimate(id: &str, site: &mut Site, survey: &Survey) -> Result<Json> {
    let mut detail = json!({});
    let Some(ports) = survey.sources.ports.get(id) else {
        return Ok(detail);
    };
    let data = crate::rules::gamedata::bundled_space_age();
    let (grid, points) = survey
        .sources
        .shore
        .as_ref()
        .map(|s| (&s.grid, s.points.as_slice()))
        .unwrap_or_else(|| {
            (
                &survey.grid,
                survey
                    .sources
                    .points
                    .get(WATER)
                    .map_or(&[][..], |v| v.as_slice()),
            )
        });
    let trial = Trial {
        data: &data,
        grid,
        area: site.area,
        occupied: &survey.existing,
        depth: Expansion::new(id).depth as i64,
        sockets: ports
            .iter()
            .filter(|(k, _)| matches!(k.as_str(), WATER | CRUDE))
            .flat_map(|(k, ps)| {
                ps.iter()
                    .map(|p| ((site.origin.0 + p.at.0, site.origin.1 + p.at.1), k.clone()))
            })
            .collect(),
        stats: Default::default(),
        refinery_end: site.origin.0
            + match id {
                ORBIT | UTILITY => 30,
                SCIENCE => 20,
                _ => 0,
            },
    };
    let mut oil = Network::default();
    let mut water = Network::default();
    for item in [CRUDE, WATER] {
        let Some(feed) = site.feeds.get_mut(item) else {
            continue;
        };
        let Some(quote) = feed.quote.as_mut() else {
            continue;
        };
        let Some(taps) = ports.get(item) else {
            continue;
        };
        if item == CRUDE && taps.len() == 1 {
            // A single direct inlet is already priced from pumpjack outlets.
            detail[item] = json!({"length":quote.length,"coarse":quote.length,"direct":true});
            continue;
        }
        let (net, other) = if item == CRUDE {
            (&mut oil, &water)
        } else {
            (&mut water, &oil)
        };
        let original = quote.length;
        let mut src = feed.source;
        let mut root = None;
        let mut missing = vec![];
        for (index, tap) in taps.iter().enumerate() {
            crate::core::taskctl::checkpoint()?;
            let start = (site.origin.0 + tap.at.0, site.origin.1 + tap.at.1);
            let goals = if index > 0 {
                let (goals, d) = fluid::select_tee_goals(&net.surface, &[], start);
                if d.is_some_and(|v| fluid::tee_distance_band(v, true) == fluid::TeeBand::Primary) {
                    goals
                } else {
                    HashSet::new()
                }
            } else if item == WATER {
                let Some((pump, out)) =
                    water_source(grid, points, start, site.area, &survey.existing)
                else {
                    break;
                };
                src = pump;
                HashSet::from([out])
            } else {
                let Some(o) = &site.oil else { break };
                o.positions
                    .iter()
                    .flat_map(|&(x, y)| {
                        [
                            (x - 2, y - 1),
                            (x + 1, y - 2),
                            (x + 2, y + 1),
                            (x - 1, y + 2),
                        ]
                    })
                    .collect()
            };
            if let Some(path) = trial.route(item, start, goals, net, other, false) {
                if index == 0 {
                    root = path.last().map(Entity::tile);
                }
                net.add(path);
                if item == CRUDE && index == 0 {
                    // The supplier may tap the collection pipes as well as the
                    // trunk. Approximate the number of wells from mean yield.
                    if let (Some(o), Some(first)) = (&site.oil, root) {
                        let count = ((feed.rate * o.wells as f64 / o.capacity).ceil() as usize)
                            .min(o.wells);
                        let mut wells = o.positions.clone();
                        wells.sort_by_key(|&p| distance(p, first));
                        for (x, y) in wells.into_iter().skip(1).take(count.saturating_sub(1)) {
                            let mut exits = [
                                (x - 2, y - 1),
                                (x + 1, y - 2),
                                (x + 2, y + 1),
                                (x - 1, y + 2),
                            ];
                            exits.sort_by_key(|&p| distance(p, first));
                            for exit in exits {
                                if net.surface.contains(&exit) {
                                    break;
                                }
                                let goals = fluid::select_tee_goals(&net.surface, &[], exit).0;
                                if let Some(link) = trial.route(item, exit, goals, net, other, true)
                                {
                                    net.add(link);
                                    net.collector += net.legs.pop().unwrap();
                                    break;
                                }
                            }
                        }
                    }
                }
            } else {
                missing.push(index);
                if index == 0 {
                    break;
                }
                net.legs.push(distance(taps[index - 1].at, tap.at) as u32);
            }
        }
        if root.is_some() {
            quote.length = net.legs.iter().sum::<u32>() + net.collector;
            if item == WATER {
                quote.source = src;
                feed.source = src;
                site.distances
                    .insert(item.into(), distance(src, feed.inlet));
            }
            site.cost += quote.length as f64 - original as f64;
        }
        detail[item] = json!({"routes":trial.stats.take(),"collector":net.collector,"root":root,"source":src,"legs":net.legs,"missing":missing,"length":quote.length,"coarse":original});
    }
    Ok(detail)
}

// Keep the ore, oil and bus search unchanged. Only the finalists can see
// the extra shore ring (256-tile search + a 12-tile placement probe).
pub(super) struct Shore {
    grid: Grid,
    points: Vec<Tile>,
}

impl Shore {
    pub(super) fn scan(core: &Grid, mut read: impl FnMut(BoxI) -> Result<Grid>) -> Result<Self> {
        const R: i64 = 256 + 12;
        // The eastern end of the existing expansion survey already covers
        // the first water inlet, including at the last legal origin.
        let mut grid = Grid::new(core.x0 + 12 - R, core.y0 - R, core.x1, core.y1 + R);
        let mut copy = |g: &Grid| {
            for (j, row) in g.cells.chunks_exact(g.w).enumerate() {
                let begin = (j + (g.y0 - grid.y0) as usize) * grid.w + (g.x0 - grid.x0) as usize;
                grid.cells[begin..begin + row.len()].copy_from_slice(row);
            }
        };
        copy(core);
        for b in [
            BoxI::new(grid.x0, core.y0, core.x0, core.y1),
            BoxI::new(grid.x0, grid.y0, grid.x1, core.y0),
            BoxI::new(grid.x0, core.y1, grid.x1, grid.y1),
        ] {
            copy(&read(b)?);
        }
        let mut points = vec![];
        for (i, &c) in grid.cells.iter().enumerate() {
            if c != b'~' {
                continue;
            }
            let x = grid.x0 + (i % grid.w) as i64;
            let y = grid.y0 + (i / grid.w) as i64;
            for d in [N, E, S, W] {
                let p = add((x, y), opposite(d), 1);
                if pump_tile_ok(&grid, p, d) {
                    points.push(p);
                }
            }
        }
        Ok(Self { grid, points })
    }
}

type Ranked = (f64, usize, Vec<Site>, Json);
type Key<'a> = (&'a str, Tile, Option<Tile>);

fn key<'a>(id: &'a str, s: &Site) -> Key<'a> {
    (id, s.origin, s.oil.as_ref().map(|o| o.field))
}

// Compute each independent multi-inlet network once. Workers never call
// the bridge or mutate a plan. Pull tasks in the frozen candidate order.
fn networks<'a>(
    ids: &[&'a str],
    survey: &Survey,
    options: &[(usize, Vec<Site>)],
    limit: usize,
) -> Result<HashMap<Key<'a>, (Site, Json)>> {
    let mut jobs = vec![];
    let mut seen = HashSet::new();
    for (_, sites) in options {
        for (&id, s) in ids.iter().zip(sites) {
            if refines_first(id)
                && survey.sources.book.is_some()
                && s.feeds.contains_key(WATER)
                && seen.insert(key(id, s))
            {
                jobs.push((id, s));
            }
        }
    }
    let n = limit.min(jobs.len());
    let queue = std::sync::Mutex::new(jobs.into_iter());
    let work = || -> Result<Vec<_>> {
        let mut batch = vec![];
        loop {
            let Some((id, s)) = queue.lock().unwrap().next() else {
                break;
            };
            let mut v = s.clone();
            let d = estimate(id, &mut v, survey)?;
            batch.push((key(id, s), (v, d)));
        }
        Ok(batch)
    };
    if n <= 1 {
        return Ok(work()?.into_iter().collect());
    }
    std::thread::scope(|scope| {
        let mut workers = vec![];
        for _ in 1..n {
            let control = crate::core::taskctl::current();
            workers.push(scope.spawn(move || match control {
                Some(c) => crate::core::taskctl::run(c, work),
                None => work(),
            }));
        }
        let mut cache: HashMap<_, _> = work()?.into_iter().collect();
        for thread in workers {
            cache.extend(thread.join().expect("fluid forecast worker panicked")?);
        }
        Ok(cache)
    })
}

pub(super) fn rank(
    ids: &[&str],
    survey: &Survey,
    options: Vec<(usize, Vec<Site>)>,
) -> Result<Option<Ranked>> {
    let n = workers(std::thread::available_parallelism().map_or(1, usize::from));
    rank_with(ids, survey, options, n, true)
}
fn workers(available: usize) -> usize {
    available.saturating_sub(1).clamp(1, 4)
}
fn rank_with(
    ids: &[&str],
    survey: &Survey,
    options: Vec<(usize, Vec<Site>)>,
    limit: usize,
    prune: bool,
) -> Result<Option<Ranked>> {
    let mut cache = networks(ids, survey, &options, limit)?;
    let mut best: Option<(usize, Ranked)> = None;
    // Narrow strips typically give a strong incumbent. Preserve the old
    // first-wins tie order with the original sequence number.
    for (order, (rank, mut sites)) in options.into_iter().enumerate().rev() {
        crate::core::taskctl::checkpoint()?;
        let mut detail = json!({});
        let mut pending = vec![];
        for (i, (&id, s)) in ids.iter().zip(&mut sites).enumerate() {
            if !s.feeds.contains_key(WATER) || survey.sources.book.is_none() {
                continue;
            }
            if let Some((v, d)) = cache.get(&key(id, s)) {
                for item in [CRUDE, WATER] {
                    if let Some(f) = v.feeds.get(item) {
                        if let (Some(old), Some(new)) = (&s.feeds[item].quote, &f.quote) {
                            s.cost += new.price() - old.price();
                        }
                        s.feeds.insert(item.into(), f.clone());
                        s.distances.insert(item.into(), v.distances[item]);
                    }
                }
                detail[id] = d.clone();
            } else {
                pending.push(i);
            }
        }
        // Ignore every inter-district detour and give every remaining
        // water and oil line zero length. The one-inlet crude line uses
        // the unchanged terrain quote. Even this lower bound must win.
        let mut floor = sites.iter().map(|s| s.cost - s.detour_cost).sum::<f64>();
        for &i in &pending {
            for item in [WATER, CRUDE] {
                if item == CRUDE
                    && survey
                        .sources
                        .ports
                        .get(ids[i])
                        .and_then(|p| p.get(item))
                        .is_some_and(|p| p.len() == 1)
                {
                    continue;
                }
                if let Some(q) = sites[i].feeds.get(item).and_then(|f| f.quote.as_ref()) {
                    floor -= q.price();
                }
            }
        }
        if prune && best.as_ref().is_some_and(|(_, v)| floor > v.0 + 1e-6) {
            continue;
        }
        for i in pending {
            let id = ids[i];
            let s = &mut sites[i];
            let d = estimate(id, s, survey)?;
            detail[id] = d.clone();
            cache.insert(key(id, s), (s.clone(), d));
        }
        for i in 0..sites.len() {
            let extra = sites
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, other)| sites[i].surcharge(other))
                .sum::<f64>();
            sites[i].cost += extra - sites[i].detour_cost;
            sites[i].detour_cost = extra;
        }
        let total = sites.iter().map(|s| s.cost).sum::<f64>();
        if best
            .as_ref()
            .is_none_or(|(k, v)| total < v.0 || (total == v.0 && order < *k))
        {
            best = Some((order, (total, rank, sites, detail)));
        }
    }
    Ok(best.map(|(_, v)| v))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pump_prefers_accessible_bank_and_skips_occupied_outlet() {
        let mut g = Grid::new(-50, -100, 400, 110);
        g.cells.fill(b'.');
        let points = [(80, -41), (100, 71), (140, 75)];
        for (x, y) in points {
            for dx in -1..=1 {
                g.cells[((y + 1 - g.y0) * g.w as i64 + x + dx - g.x0) as usize] = b'~';
            }
        }
        let area = BoxI::new(-12, -36, 350, 60);
        let pick = |taken: &[BoxI]| water_source(&g, &points, (80, 9), area, taken);
        assert_eq!(pick(&[]), Some(((100, 71), (100, 70))));
        assert_eq!(
            pick(&[BoxI::new(99, 69, 102, 71)]),
            Some(((140, 75), (140, 74)))
        );
    }

    #[test]
    fn reprice_first_inlet_instead_of_cheapest_future_tap() {
        let survey = water_survey();
        let s = water_site(&survey, ORBIT, 0);
        let old = s.feeds[WATER].quote.as_ref().unwrap().length;
        let (_, _, chosen, detail) = rank(&[ORBIT], &survey, vec![(4, vec![s])])
            .unwrap()
            .unwrap();
        let revised = chosen[0].feeds[WATER].quote.as_ref().unwrap().length;
        assert!(revised > old, "{old} {revised} {detail}");
        assert!(detail[ORBIT][WATER]["legs"][0].as_u64().unwrap() >= 132);
    }
    fn water_survey() -> Survey {
        let mut grid = Grid::new(-64, -100, 550, 120);
        grid.cells.fill(b'.');
        for x in 68..=72 {
            grid.cells[181 * grid.w + (x - grid.x0) as usize] = b'~';
        }
        let mut survey = Survey {
            existing: vec![],
            plain: Plain::new(&grid),
            grid,
            sources: Sources::default(),
        };
        for id in [ORBIT, BLUE] {
            let mut ports = cost::Ports::new();
            for m in ["a", "b", "c", "d"] {
                cost::add_ports(&mut ports, id, WATER, 1., false, m);
            }
            survey.sources.ports.insert(id.into(), ports);
        }
        survey.sources.points.insert(WATER.into(), vec![(70, 80)]);
        survey.price_distances(vec![(30, 10)], None).unwrap();
        survey
    }
    fn water_site(s: &Survey, id: &str, x: i64) -> Site {
        priced(
            id,
            (x, 0),
            160,
            &Rates::from([(WATER.into(), 4.)]),
            &s.sources,
            None,
        )
        .unwrap()
    }
    fn stable(mut v: Ranked) -> Json {
        for item in [CRUDE, WATER] {
            for id in [BLUE, ORBIT] {
                if let Some(routes) = v.3[id][item]["routes"].as_array_mut() {
                    for leg in routes {
                        leg.as_object_mut().unwrap().remove("time_s");
                    }
                }
            }
        }
        json!(v)
    }

    #[test]
    fn outside_shore_is_seen_without_moving_core_grid() {
        let mut s = water_survey();
        let mut site = water_site(&s, ORBIT, -35);
        let edge = s.grid.x0;
        let extra = Shore::scan(&s.grid, |b| {
            let mut g = Grid::new(b.x0, b.y0, b.x1, b.y1);
            g.cells.fill(b'.');
            for y in 11..=15 {
                if b.contains_tile((edge - 8, y)) {
                    g.cells[((y - b.y0) * g.w as i64 + edge - 8 - b.x0) as usize] = b'~';
                }
            }
            Ok(g)
        })
        .unwrap();
        s.sources.shore = Some(extra);
        let d = estimate(ORBIT, &mut site, &s).unwrap();
        assert_eq!(site.feeds[WATER].source, (edge - 7, 13), "{d}");
        assert_eq!(s.grid.x0, edge);
        assert_eq!(s.sources.points[WATER], [(70, 80)]);
    }

    #[test]
    fn platform_oil_tees_into_science_and_uses_construction_budgets() {
        let mut g = Grid::new(-96, -150, 500, 130);
        g.cells.fill(b'.');
        let mut s = Survey {
            existing: vec![],
            plain: Plain::new(&g),
            grid: g,
            sources: Sources::default(),
        };
        let mut ports = cost::Ports::new();
        for (i, m) in ["first", "second", "third", "platform"]
            .into_iter()
            .enumerate()
        {
            cost::add_ports(&mut ports, ORBIT, CRUDE, 1., i == 3, m);
        }
        s.sources.ports.insert(ORBIT.into(), ports);
        s.sources.fields = oil_fields(&[(190, -76, 5_400_000.)]);
        s.price_distances(vec![(30, 10)], None).unwrap();
        let mut site = priced(
            ORBIT,
            (0, 0),
            160,
            &Rates::from([(CRUDE.into(), 4.)]),
            &s.sources,
            None,
        )
        .unwrap();
        let d = estimate(ORBIT, &mut site, &s).unwrap();
        let oil = &d[CRUDE];
        assert_eq!(oil["missing"], json!([]), "{d}");
        assert_eq!(oil["legs"].as_array().unwrap().len(), 4);
        let routes = oil["routes"].as_array().unwrap();
        let last = routes.last().unwrap();
        assert_eq!(last["inlet"], json!([344, 13]));
        assert_ne!(last["exit"], oil["root"]);
        assert!(last["exit"].is_array());
        for v in routes {
            assert!(fluid::ROUTE_PAD
                .into_iter()
                .zip(fluid::ROUTE_BUDGET)
                .any(|(pad, budget)| v["pad"] == pad && v["budget"] == budget));
        }
    }

    #[test]
    fn worker_count_leaves_a_cpu_for_the_game() {
        assert_eq!([1, 2, 3, 4, 5, 64].map(workers), [1, 1, 2, 3, 4, 4]);
    }

    #[test]
    fn four_workers_match_serial_prices_and_ties() {
        let s = water_survey();
        let mut choices = vec![];
        for (rank, x) in [0, 5, 10, 15, 20, 25].into_iter().enumerate() {
            choices.push((rank, vec![water_site(&s, ORBIT, x)]));
        }
        let run = |threads| {
            stable(
                rank_with(&[ORBIT], &s, choices.clone(), threads, true)
                    .unwrap()
                    .unwrap(),
            )
        };
        assert_eq!(run(1), run(4));
    }

    #[test]
    fn lower_bound_preserves_first_tie_and_winner() {
        let s = water_survey();
        let a = water_site(&s, ORBIT, 5);
        let mut expensive = water_site(&s, ORBIT, 10);
        expensive.cost += 10000.;
        let choices = vec![(0, vec![a.clone()]), (1, vec![expensive]), (2, vec![a])];
        let run = |prune| {
            stable(
                rank_with(&[ORBIT], &s, choices.clone(), 1, prune)
                    .unwrap()
                    .unwrap(),
            )
        };
        let result = run(true);
        assert_eq!(result[1], 0);
        assert_eq!(result, run(false));
    }
}
