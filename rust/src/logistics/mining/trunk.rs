//! Split a pure feed upstream of its merge. The root owns the new splitter,
//! including the second output, so removing a branch leaves a working line.
use super::*;
use crate::core::{BoxI, JsonExt};
use crate::logistics::reserve;

pub(super) struct Branch {
    pub root: String,
    pub item: String,
    pub old: Entity,
    pub splitter: Entity,
    pub outlet: Tile,
    pub path: Vec<Entity>,
    pub capacity: f64,
}

impl Branch {
    pub fn removal(&self) -> Json {
        let (x, y) = (self.old.x as f64, self.old.y as f64);
        json!([[x + 0.2, y + 0.2], [x + 0.8, y + 0.8]])
    }
    pub fn install(&self, r: &mut SupplyRec) {
        r.feeds
            .get_mut(&self.item)
            .unwrap()
            .tiles
            .retain(|&t| t != self.old.tile());
        let e = r
            .entities
            .iter_mut()
            .find(|e| e.tile() == self.old.tile() && is_belt(&e.name))
            .unwrap();
        *e = self.splitter.clone();
    }
}

fn worth_it(direct: i64, branch: i64, feed: &Feed, need: f64, throughput: f64) -> bool {
    need > 0.
        && branch < direct
        && feed.can_supply_tap(need)
        && feed.load + need <= throughput + 1e-9
}

fn blocked(t: Tile, bus: Option<&BusState>, future: &[BoxI]) -> bool {
    if future.iter().any(|b| b.contains_tile(t)) {
        return true;
    }
    let Some(st) = bus else { return false };
    let g = st.geom();
    if st.crossings.iter().any(|r| r.col == t.0)
        || st.lane_gaps.iter().any(|(&i, gaps)| {
            g.lane_row(i) == t.1 && gaps.iter().any(|&(l, r)| (l..=r).contains(&t.0))
        })
        || (t.0 >= st.x0 && t.0 <= st.end_x && st.lanes.iter().any(|l| g.lane_row(l.index) == t.1))
    {
        return true;
    }
    // electrify::split_supply clears the replacement and a two-tile border.
    st.modules.iter().any(|m| {
        let b = BoxI::new(m.x, m.y, m.x + m.width, m.y + m.height);
        b.expanded(2).contains_tile(t)
            || m.ports.iter().any(|p| {
                let (x, y) = p.outside();
                (x - t.0).abs() <= 2 && (y - t.1).abs() <= 2
            })
    })
}

fn straight<'a>(r: &'a SupplyRec, item: &str) -> Vec<&'a Entity> {
    let pure: HashSet<_> = pure_tap_tiles(r, item).into_iter().collect();
    let belts: HashMap<_, _> = r
        .entities
        .iter()
        .filter(|e| {
            pure.contains(&e.tile())
                && is_belt(&e.name)
                && e.role != "bus-cross"
                && e.role != "mine"
                && e.role != "merge"
                && e.meter.is_none()
        })
        .map(|e| (e.tile(), e))
        .collect();
    let mut result = vec![];
    for e in r.entities.iter().filter(|e| belts.contains_key(&e.tile())) {
        if [-1, 1].into_iter().all(|step| {
            belts
                .get(&add(e.tile(), e.d, step))
                .is_some_and(|p| p.d == e.d)
        }) {
            result.push(e);
        }
    }
    result
}

pub(super) fn enabled(share: bool, mode: &str, surface: &str) -> bool {
    share && mode == "instant" && crate::rules::surface_ctx::canonical_planet(surface) == "nauvis"
}

// Called only after the ordinary water-fill retry. Lua indices are one-based.
pub(super) fn obstructed(check: &Json, ranges: &[std::ops::Range<usize>]) -> bool {
    let conflict = check.list_of("conflicts").iter().map(|r| &r["i"]);
    conflict.chain(check.list_of("exists_indices")).any(|i| {
        i.as_u64()
            .and_then(|i| i.checked_sub(1))
            .is_some_and(|i| ranges.iter().any(|r| r.contains(&(i as usize))))
    })
}

impl Supplier {
    // A root that already occupies the useful part of a field can feed a
    // second inlet even when no more drills fit. Never require a free drill site.
    pub(super) fn tap_fields(&self, item: &str, need: f64, goal: Tile) -> Result<Vec<BoxI>> {
        let roots: Vec<_> = self
            .recs
            .values()
            .filter_map(|r| {
                let f = r.feeds.get(item)?;
                if !f.can_supply_tap(need) {
                    return None;
                }
                ore::Source::mine(ore::current(&r.mines, item)?, f.load)
            })
            .collect();
        if roots.is_empty() {
            return Ok(vec![]);
        }
        let q = self.planned_sources.get(item);
        let active = self.c.active_district_id();
        let mut fields = Vec::new();
        let data = self.data();
        for c in self.clusters(item, goal, WIDE_MINE_RADIUS)? {
            let Some(b) = ore::bounds(&c["box"]) else {
                continue;
            };
            if !roots.iter().any(|r| r.matches(b, 16, 64.)) {
                continue;
            }
            if let Some(q) = q {
                if !q.planned(b) {
                    continue;
                }
                let used = self
                    .c
                    .with_snap(|s| ore::booked(s, &active, item, None, b, &data))
                    .ok_or_else(|| supply_err("缺少分接矿簇储量账本"))?;
                if c["amount"].as_f64().unwrap_or(0.) + 1e-6
                    < (used + q.rate.max(need)) * ore::HORIZON
                {
                    continue;
                }
            }
            fields.push(b);
        }
        Ok(fields)
    }

    // The direct belt starts outside a drill template. Bound its maximum
    // displacement from any drill in either orientation, including the
    // outer mining radius. A tie still needs an exact routing comparison.
    pub(super) fn direct_lower_bound(&self, spec: &MineSpec, goal: Tile) -> Result<i64> {
        if !self.planned_sources.contains_key(&spec.resource) || spec.drill == BIG_DRILL {
            return Ok(0);
        }
        let mut layouts = vec![self.build_mine(spec)?];
        if spec.drills >= 2 {
            layouts.push(build_two_row_mine(spec, &self.data())?);
        }
        let mut reach = 0;
        for l in layouts {
            let Some(port) = l.ports.iter().find(|p| p.kind == "out") else {
                return Ok(0);
            };
            let (x, y) = port.outside();
            for t in l
                .entities
                .iter()
                .filter(|e| e.role == "drill")
                .flat_map(|e| self.mining_area(e))
            {
                reach = reach.max((t.0 - x).abs() + (t.1 - y).abs());
            }
        }
        if reach == 0 {
            return Ok(0);
        }
        let fields = self.clusters(&spec.resource, goal, WIDE_MINE_RADIUS)?;
        Ok(fields
            .iter()
            .filter_map(|c| ore::bounds(&c["box"]))
            .map(|b| {
                let dx = (b.x0 - goal.0).max(goal.0 - b.x1).max(0);
                let dy = (b.y0 - goal.1).max(goal.1 - b.y1).max(0);
                (dx + dy - reach).max(0)
            })
            .min()
            .unwrap_or(0))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn branch(
        &self,
        item: &str,
        need: f64,
        field: BoxI,
        goal: Tile,
        gdir: i64,
        planned: &[Entity],
        taken: &TS,
        belt: &str,
        access: Option<&TS>,
        direct: i64,
    ) -> Result<Option<Branch>> {
        let data = self.data();
        let bus = self.c.bus_state(None);
        let mut future = reserve::planned(&self.c);
        if let Some(b) = self.pending_bus_area {
            future.push(b);
        }
        let active = self.c.active_district_id();
        let occupied: HashSet<_> = self
            .built_entities()
            .iter()
            .flat_map(Entity::tiles)
            .chain(self.c.bus_entities(None).iter().flat_map(Entity::tiles))
            .collect();
        let mut candidates = Vec::new();
        let tech = self.c.tech();
        for (sid, r) in &self.recs {
            let Some(feed) = r.feeds.get(item) else {
                continue;
            };
            if !feed.can_supply_tap(need)
                || !ore::current(&r.mines, item)
                    .and_then(|m| ore::Source::mine(m, feed.load))
                    .is_some_and(|q| q.matches(field, 16, 64.))
            {
                continue;
            }
            if let Some(job) = r.job {
                let status = self.c.job_status(job)?;
                if status["state"]
                    .as_str()
                    .is_some_and(|s| !matches!(s, "done" | "done_with_conflicts" | "gone"))
                {
                    continue;
                }
            }
            let drills: Vec<_> = Self::legs(r)
                .into_iter()
                .filter(|(k, _)| k == item)
                .flat_map(|(_, v)| v)
                .collect();
            if drills.is_empty() || self.ore_left(&drills, item)? == 0 {
                continue;
            }
            let mut guarded = HashSet::new();
            for rec in self.recs.values() {
                for m in rec.mines.iter().filter(|m| m["tap"] == sid.as_str()) {
                    for key in ["at", "gate"] {
                        if let Ok(t) = serde_json::from_value::<Tile>(m[key].clone()) {
                            guarded.insert(t);
                        }
                    }
                }
            }
            for e in straight(r, item) {
                let src = e.tile();
                if guarded.contains(&src)
                    || taken.contains(&src)
                    || blocked(src, bus.as_ref(), &future)
                {
                    continue;
                }
                let tier = bus
                    .as_ref()
                    .and_then(|st| st.tier_map.get(&e.name))
                    .unwrap_or(&e.name);
                let Some(speed) = data.belts.get(tier).map(|b| b.items_per_s) else {
                    continue;
                };
                let limit = speed.min(data.belts[belt].items_per_s);
                if !worth_it(direct, 0, feed, need, speed) || need > limit + 1e-9 {
                    continue;
                }
                let split = data.splitter_for(tier)?;
                if !tech.entity_enabled(&split, &data) {
                    continue;
                }
                for dir in [left_of(e.d), right_of(e.d)] {
                    let t = add(src, dir, 1);
                    let out = add(t, e.d, 1);
                    let back = add(t, opposite(e.d), 1);
                    let lower = (out.0 - goal.0).abs() + (out.1 - goal.1).abs() + 1;
                    if lower >= direct
                        || blocked(t, bus.as_ref(), &future)
                        || [t, back, out]
                            .iter()
                            .any(|p| taken.contains(p) || occupied.contains(p))
                    {
                        continue;
                    }
                    let splitter = make(&data, &split, t.0.min(src.0), t.1.min(src.1), e.d)?
                        .role("trunk-splitter");
                    if ![src, t].iter().all(|p| splitter.tiles().any(|v| v == *p)) {
                        continue;
                    }
                    let mut old = e.clone();
                    old.name = tier.clone();
                    candidates.push((lower, sid, old, splitter, t, out, back, limit));
                }
            }
        }
        candidates.sort_by_key(|c| c.0);
        let mut best = None;
        let mut bound = direct;
        let mut trials = 0;
        for (lower, sid, old, splitter, side, out, back, capacity) in candidates {
            if lower >= bound || trials >= 12 {
                break;
            }
            let ledger_ok = self
                .c
                .with_snap(|s| {
                    s.assets.assets.values().any(|a| {
                        a.owner == "ai"
                            && a.district_id == active
                            && a.module_id == *sid
                            && a.name == old.name
                            && (a.x, a.y) == old.tile()
                    })
                })
                .unwrap_or(false);
            if !ledger_ok {
                continue;
            }
            let grid = self.scan_grid_cached(side.0 - 2, side.1 - 2, side.0 + 3, side.1 + 3)?;
            if ![out, side, back].iter().all(|&t| is_free_ch(grid.at(t))) {
                continue;
            }
            trials += 1;
            let mut avoid = taken.clone();
            avoid.extend([side, back, old.tile()]);
            let route = self.route(
                belt, out, old.d, goal, gdir, planned, &avoid, false, true, None, false, None,
                access,
            );
            let path = match route {
                Err(e) if is_supply_err(&e) => continue,
                Err(e) => return Err(e),
                Ok(path) => path,
            };
            let n = reserve::span(&path);
            if n >= bound
                || path
                    .first()
                    .is_none_or(|p| p.tile() != out || p.d == opposite(old.d))
                || reserve::touches(&future, &path)
            {
                continue;
            }
            // The engine may have lost the belt or a player may have replaced it.
            let check = self.c.bridge().call(
                "check_placement",
                json!({"entities":self.c.to_specs(std::slice::from_ref(&old)),
                "surface":self.c.surface(),"mode":"instant","verify_owned":true}),
            )?;
            if check["preflight"]["owned_exists"] != 1 {
                continue;
            }
            bound = n;
            best = Some(Branch {
                root: sid.clone(),
                item: item.to_string(),
                old,
                splitter,
                outlet: side,
                path,
                capacity,
            });
        }
        Ok(best)
    }
}

// Existing branches must still receive material from a replacement mine.
// Supply entities are appended in path order, before each tap's outlet.
pub(super) fn upstream(
    recs: &IndexMap<String, SupplyRec>,
    rec: &SupplyRec,
    item: &str,
) -> Option<(SupplyRec, Option<(Tile, i64)>)> {
    let mut taps = HashSet::new();
    for child in recs.values() {
        for m in child
            .mines
            .iter()
            .filter(|m| m["tap"] == rec.id.as_str() && m["item"] == item)
        {
            if let Ok(t) = serde_json::from_value::<Tile>(m["at"].clone()) {
                taps.insert(t);
            }
            // Only splitter branches have a gate tile on the root's own entity;
            // arm taps store the downstream circuit-monitor tile (often rec.target) in `gate`.
            if !m["splitter"].is_null() {
                if let Ok(t) = serde_json::from_value::<Tile>(m["gate"].clone()) {
                    taps.insert(t);
                }
            }
        }
    }
    if taps.is_empty() {
        return None;
    }
    let mut r = rec.clone();
    let mut before = HashSet::new();
    let mut inlet = None;
    let mixed = rec.items.len() > 1;
    for e in &rec.entities {
        // Mixed supply records prepend the downstream merge belt at `rec.target` as entities[0];
        // it sits downstream of both single-item legs and must never cut off an item leg early.
        if mixed && e.tiles().any(|t| t == rec.target) && !is_splitter(&e.name) {
            continue;
        }
        if e.tiles().any(|t| taps.contains(&t)) {
            if is_splitter(&e.name) {
                let back = opposite(e.d);
                inlet = e
                    .tiles()
                    .map(|t| add(t, back, 1))
                    .find(|t| !before.contains(t))
                    .map(|t| (t, e.d));
            }
            break;
        }
        before.extend(e.tiles());
    }
    r.feeds.get_mut(item)?.tiles.retain(|t| before.contains(t));
    Some((r, inlet))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn root() -> SupplyRec {
        let entities: Vec<_> = (0..12)
            .map(|x| Entity::new("transport-belt", x, 0, 1, 1, E))
            .collect();
        let feed = Feed {
            tiles: entities.iter().map(Entity::tile).collect(),
            load: 1.,
            cap: 3.,
            parent: None,
            tappable: true,
        };
        SupplyRec {
            id: "r".into(),
            items: vec!["iron-ore".into(), "coal".into()],
            target: (11, 0),
            d: E,
            entities,
            job: None,
            mines: vec![],
            feeds: IndexMap::from([("iron-ore".into(), feed)]),
            fluid: None,
        }
    }
    #[test]
    fn preflight_keeps_a_branch_when_only_the_other_leg_needs_fill() {
        assert!(enabled(true, "instant", "nauvis"));
        assert!(!enabled(true, "character", "nauvis"));
        assert!(!enabled(true, "ghost", "nauvis"));
        let range = 2..6;
        let branch = std::slice::from_ref(&range);
        assert!(!obstructed(
            &json!({"conflicts":[{"i":2,"reason":"water"}],"exists_indices":[7]}),
            branch
        ));
        assert!(obstructed(&json!({"conflicts":[{"i":3}]}), branch));
        assert!(obstructed(&json!({"exists_indices":[6]}), branch));
        assert!(!obstructed(&json!({"conflicts":[]}), branch));
    }
    #[test]
    fn split_only_when_shorter_and_below_both_limits() {
        let mut f = root().feeds["iron-ore"].clone();
        assert!(worth_it(100, 99, &f, 2., 15.));
        assert!(!worth_it(100, 100, &f, 2., 15.));
        assert!(!worth_it(100, 101, &f, 2., 15.));
        assert!(!worth_it(100, 90, &f, 2.1, 15.));
        f.cap = 30.;
        f.load = 14.;
        assert!(!worth_it(100, 90, &f, 2., 15.));
    }
    #[test]
    fn avoid_mixed_ends_foreign_tiles_bus_gaps_crossings_and_future_sites() {
        let mut r = root();
        let mut other = r.feeds["iron-ore"].clone();
        other.tiles = vec![(6, 0)];
        r.feeds.insert("coal".into(), other);
        assert_eq!(
            straight(&r, "iron-ore")
                .iter()
                .map(|e| e.x)
                .collect::<Vec<_>>(),
            [1, 2, 3, 4, 8, 9]
        );
        let mut st = BusState::new(50, 50);
        st.lane_gaps.insert(2, vec![(1, 3)]);
        st.crossings.push(crate::geometry::bus_layout::CrossRec {
            id: "old".into(),
            col: 7,
            groups: 1,
            entities: vec![],
            top: (7, 0),
            exit: (7, 30),
            anchor: (7, 12),
            fluid: None,
        });
        assert!(blocked((7, 15), Some(&st), &[]));
        assert!(blocked((2, st.geom().lane_row(2)), Some(&st), &[]));
        assert!(blocked((4, 3), Some(&st), &[BoxI::new(4, 1, 8, 9)]));
        assert!(!blocked((4, 3), Some(&st), &[]));
    }
    #[test]
    fn replacement_is_owned_by_root_and_repair_feeds_all_children() {
        let mut r = root();
        let b = Branch {
            root: r.id.clone(),
            item: "iron-ore".into(),
            old: r.entities[6].clone(),
            splitter: Entity::new("splitter", 6, 0, 1, 2, E).role("trunk-splitter"),
            outlet: (6, 1),
            path: vec![],
            capacity: 15.,
        };
        b.install(&mut r);
        assert!(!r.feeds["iron-ore"].tiles.contains(&(6, 0)));
        let mut child = root();
        child.id = "s".into();
        child.entities.clear();
        child
            .mines
            .push(json!({"tap":"r","item":"iron-ore","at":[6,0],"gate":[6,1]}));
        let key = ("r".into(), "iron-ore".into());
        child.feeds["iron-ore"].parent = Some(key.clone());
        let mut recs = IndexMap::from([("r".into(), r), ("s".into(), child)]);
        add_load(&mut recs, &key, 1.);
        assert!(rename(&mut recs, "r", "renamed"));
        assert_eq!(tapped_by(&recs, "renamed"), ["s"]);
        let r = &recs["renamed"];
        let (up, join) = upstream(&recs, r, "iron-ore").unwrap();
        assert!(up.feeds["iron-ore"].tiles.iter().all(|p| p.0 < 6));
        assert_eq!(join, Some(((5, 1), E)));
        assert_eq!(repair_rate(r.feeds["iron-ore"].load, Some(1.), false), 2.);
        forget(&mut recs, "s").unwrap();
        assert_eq!(recs["renamed"].feeds["iron-ore"].load, 1.);
        assert_eq!(recs["renamed"].entities[6].name, "splitter");
    }

    #[test]
    fn upstream_keeps_mixed_root_leg_before_arm_tap() {
        // Mixed root stores downstream merge belt rec.target=(0,0) at entities[0],
        // followed by copper leg (10..14,0) and coal leg (20..30,0).
        let mut entities = vec![Entity::new("transport-belt", 0, 0, 1, 1, W)];
        entities.extend((10..14).map(|x| Entity::new("transport-belt", x, 0, 1, 1, W)));
        let coal_ents: Vec<_> = (20..30)
            .map(|x| Entity::new("transport-belt", x, 0, 1, 1, W))
            .collect();
        let coal_tiles: Vec<Tile> = coal_ents.iter().map(Entity::tile).collect();
        entities.extend(coal_ents);
        let r = SupplyRec {
            id: "p6:s1".into(),
            items: vec!["copper-ore".into(), "coal".into()],
            target: (0, 0),
            d: W,
            entities,
            job: None,
            mines: vec![],
            feeds: IndexMap::from([(
                "coal".into(),
                Feed {
                    tiles: coal_tiles,
                    load: 0.1125,
                    cap: 0.5,
                    parent: None,
                    tappable: true,
                },
            )]),
            fluid: None,
        };
        let mut child = root();
        child.id = "p6:s3".into();
        child.entities.clear();
        // Arm tap grabs from (28,0) with circuit-monitor gate at rec.target=(0,0).
        child
            .mines
            .push(json!({"tap":"p6:s1","item":"coal","at":[28,0],"gate":[0,0]}));
        let recs = IndexMap::from([("p6:s1".into(), r), ("p6:s3".into(), child)]);
        let (up, join) = upstream(&recs, &recs["p6:s1"], "coal").unwrap();
        assert_eq!(join, None);
        let kept = &up.feeds["coal"].tiles;
        assert_eq!(kept.len(), 8, "expected coal tiles 20..28 upstream of arm tap, got {kept:?}");
        assert!(kept.iter().all(|t| (20..28).contains(&t.0)));
    }
}
pub(super) fn repair_rate(load: f64, rate: Option<f64>, adding: bool) -> f64 {
    if adding {
        rate.unwrap_or(load)
    } else {
        rate.unwrap_or(load).max(load)
    }
}
