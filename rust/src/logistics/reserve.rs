//! 东侧预留不进入禁止施工的障碍索引。旧账本缺字段时直接沿用原路。
use super::LogisticsContext;
use crate::core::{BoxI, Map, Result, Tile};
use crate::geometry::{routers::belt_router::FxSet, templates::base::Entity};
use crate::perception::scanner::{is_free_ch, is_site_free_ch, Grid};
use serde_json::json;

const KEY: &str = "east_reserve";
pub(crate) const PLAN: &str = "_nauvis_district_plan";

pub(crate) fn pending(s:&crate::world::WorldSnapshot, ignore:Option<&str>) -> Vec<BoxI> {
    let Some(sites)=s.district_data.get(PLAN).and_then(|p|p["sites"].as_object()) else {
        return Vec::new();
    };
    sites.iter().filter(|(id,_)|Some(id.as_str())!=ignore && !s.spatial.districts.contains_key(*id))
        .filter_map(|(_,site)| serde_json::from_value(site["area"].clone()).ok()).collect()
}
// 实测各组 549、398、358、599 格，最大值向上对齐半个区块。
const WIDTH: i64 = 608;

// End-to-end leases measured 713 and 721 tiles (including the west apron).
// Round the larger footprint up to a full chunk, then subtract the apron.
pub(crate) fn width(id: &str) -> i64 {
    match id.strip_prefix("bus-").unwrap_or(id) {
        "nauvis-orbit" => (721 + 31) / 32 * 32 - 12,
        _ => WIDTH,
    }
}

/// Full built leases plus their recorded extensions. Pending plans are
/// checked separately so a fresh plan never excludes its own candidates.
pub(crate) fn leases(s: &crate::world::WorldSnapshot, ignore: Option<&str>) -> Vec<BoxI> {
    s.spatial.districts.iter().filter(|(id,_)| Some(id.as_str()) != ignore)
        .flat_map(|(id,d)| std::iter::once(d.bounds).chain(read(&d.metadata,id,ignore)))
        .collect()
}

pub(crate) fn creation_obstacles(s: &crate::world::WorldSnapshot, id: &str) -> Vec<BoxI> {
    let mut obstacles=fixed_obstacles(s,id);
    obstacles.extend(pending(s,Some(id)));
    obstacles
}

pub(crate) fn fixed_obstacles(s: &crate::world::WorldSnapshot, id: &str) -> Vec<BoxI> {
    let mut obstacles = s.spatial_registry().query_obstacles(None, &[id.into()], &[], true, true);
    obstacles.extend(s.spatial.districts.iter().filter_map(|(owner,d)|read(&d.metadata,owner,Some(id))));
    obstacles.extend(s.assets.assets.values().filter(|a|matches!(a.name.as_str(),
        "boiler" | "steam-engine" | "steam-turbine" | "nuclear-reactor" | "heat-exchanger"
        | "rocket-silo" | "oil-refinery" | "offshore-pump" | "pumpjack" | "electric-mining-drill"))
        .map(|a|BoxI::new(a.x,a.y,a.x+a.w,a.y+a.h)));
    obstacles
}

fn available(bounds: BoxI, end: i64, obstacles: &[BoxI]) -> i64 {
    let strip = BoxI::new(bounds.x1, bounds.y0, end, bounds.y1);
    obstacles
        .iter()
        .filter(|b| b.overlaps(&strip))
        .map(|b| b.x0 - 4)
        .min()
        .unwrap_or(end)
        .max(bounds.x1)
}
pub(crate) fn update(meta: &mut Map, new: bool, bounds: BoxI, origin: i64, obstacles: &[BoxI]) {
    let planned = width(meta.get("bus_id").and_then(|v| v.as_str()).unwrap_or(""));
    let want = if new {
        origin + planned
    } else if let Some(end) = meta.get(KEY).and_then(|v| v["end"].as_i64()) {
        end
    } else {
        return;
    };
    let end = available(bounds, want, obstacles);
    let reason = if end <= bounds.x1 {
        "已用完或没有东侧空间"
    } else if end < origin + planned {
        "东侧有障碍，缩短预留"
    } else if planned > WIDTH {
        "实测最大总宽 721 格，按区块取整至 736 格，含原点以西 12 格"
    } else {
        "按实测最大组宽度向上取整"
    };
    meta.insert(KEY.into(),json!({"width":planned,"end":end,"area":(end>bounds.x1).then(||BoxI::new(bounds.x1,bounds.y0,end,bounds.y1)),"reason":reason}));
}

pub(crate) fn release_if_idle(
    s: &crate::world::WorldSnapshot,
    id: &str,
    abandon: &str,
) -> Option<crate::world::DistrictLease> {
    let mut lease = s.spatial.districts.get(id)?.clone();
    if !lease.metadata.contains_key(KEY)
        || s.plans.values().any(|p| {
            p.plan_id != abandon
                && p.plan.district_id == id
                && !matches!(p.status.as_str(), "done" | "abandoned" | "cancelled")
        })
    {
        return None;
    }
    lease.metadata.insert(
        KEY.into(),
        json!({"reason":"计划已放弃，区内无待建需求","area":null}),
    );
    Some(lease)
}

/// The district gave back its room to grow because no plan there still needs it.
pub(crate) fn released(ctx: &LogisticsContext) -> bool {
    let id = ctx.active_district_id();
    ctx.with_snap(|s| s.spatial.districts.get(&id).is_some_and(|d| is_released(&d.metadata))).unwrap_or(false)
}

/// Only a release drops the planned end; a reserve that is used up keeps it.
fn is_released(meta: &Map) -> bool {
    meta.get(KEY).is_some_and(|v| v["area"].is_null() && v["end"].is_null())
}

// 以原算法的胜出位置为中心，保持同一档地形要求和至多六格偏移。
pub(crate) fn nearby(
    at: Tile,
    g: &Grid,
    dims: (usize, usize, usize),
    ore: bool,
    obstacles: &[BoxI],
    main: bool,
) -> Tile {
    let (w, n, s) = (dims.0 as i64, dims.1 as i64, dims.2 as i64);
    let free = if ore { is_free_ch } else { is_site_free_ch };
    let room = |(x, y): Tile| {
        let b = BoxI::new(x - 12, y - 36, x + w.max(240) - 12, y + 60);
        let end = available(b, x + WIDTH, obstacles);
        let clear = (x + w..end.min(g.x1))
            .take_while(|&xx| (y - n..y + s).all(|yy| is_free_ch(g.at((xx, yy)))))
            .count();
        (clear, end - x)
    };
    let mut best = (room(at), at);
    for dx in (-6i64..=6).step_by(2) {
        for dy in (-6i64..=6).step_by(2) {
            if dx.abs() + dy.abs() > 6 {
                continue;
            }
            let (x, y) = (at.0 + dx, at.1 + dy);
            if main && x * x + y * y > at.0 * at.0 + at.1 * at.1 {
                continue;
            }
            let lease = BoxI::new(x - 12, y - 36, x + w.max(240) - 12, y + 60).expanded(4);
            if obstacles.iter().any(|b| b.overlaps(&lease)) {
                continue;
            }
            let score = room((x, y));
            if score > best.0 && (x..x + w).all(|xx| (y - n..y + s).all(|yy| free(g.at((xx, yy)))))
            {
                best = (score, (x, y))
            }
        }
    }
    best.1
}

fn read(meta: &Map, owner: &str, ignore: Option<&str>) -> Option<BoxI> {
    if Some(owner) == ignore {
        return None;
    }
    serde_json::from_value(meta.get(KEY)?.get("area")?.clone()).ok()
}
pub(crate) fn areas(ctx: &LogisticsContext, ignore: Option<&str>) -> Vec<BoxI> {
    ctx.with_snap(|s| {
        s.spatial
            .districts
            .iter()
            .filter_map(|(id, d)| read(&d.metadata, id, ignore))
            .chain(pending(s, ignore))
            .collect()
    })
    .unwrap_or_default()
}

pub(super) fn span(v: &[Entity]) -> i64 {
    v.windows(2)
        .map(|p| (p[1].x - p[0].x).abs() + (p[1].y - p[0].y).abs())
        .sum::<i64>()
        + 1
}
fn lane(b: BoxI, t: Tile) -> bool {
    // 每隔 128 格一条南北通道，横线沿上下边缘走。
    (t.0 - b.x0).rem_euclid(128) < 4 || t.1 < b.y0 + 3 || t.1 >= b.y1 - 3
}
type Tiles = FxSet<Tile>;

pub(super) fn planned(ctx:&LogisticsContext) -> Vec<BoxI> {
    ctx.with_snap(|s| pending(s,None)).unwrap_or_default()
}

pub(crate) fn block(areas:&[BoxI], avoid:&mut impl Extend<Tile>) {
    for b in areas {
        avoid.extend((b.x0..b.x1).flat_map(|x| (b.y0..b.y1).map(move |y| (x,y))));
    }
}

pub(crate) fn touches(areas:&[BoxI], entities:&[Entity])->bool {
    !areas.is_empty() && entities.iter().flat_map(Entity::tiles).any(|t|areas.iter().any(|b|b.contains_tile(t)))
}

// Future districts get a strict first pass, even if a bypass exceeds the
// normal detour budget for east extensions of existing districts.
fn outside(direct:Vec<Entity>, future:&[BoxI], avoid:&Tiles, solve:impl Fn(&Tiles,&[BoxI])->Result<Vec<Entity>>)->Result<Vec<Entity>> {
    let hit:Vec<_> = future.iter().copied()
        .filter(|b| touches(std::slice::from_ref(b), &direct)).collect();
    if hit.is_empty() {return Ok(direct);}
    let mut blocked=avoid.clone();
    block(future,&mut blocked);
    match solve(&blocked, &hit) {
        Ok(path) if !touches(future,&path)=>return Ok(path),
        Err(e) if !super::mining::is_supply_err(&e)=>return Err(e),
        _=>{}
    }
    eprintln!("供料线找不到避开待建区 {future:?} 的可行路线，临时穿过预留地，起终点 {:?} {:?}",direct.first().map(Entity::tile),direct.last().map(Entity::tile));
    Ok(direct)
}
// A short route can cut across the centre of a 736-tile lease.
// The endpoint envelope alone need not include either end of that lease.
pub(super) fn bypass_bounds(a: Tile, b: Tile, direct: i64, hit: &[BoxI]) -> (i64, i64, i64, i64) {
    let distance = (a.0 - b.0).abs() + (a.1 - b.1).abs();
    let pad = direct.max(distance) - (distance + 1) / 2;
    let mut bounds = BoxI::new(a.0.min(b.0) - pad, a.1.min(b.1) - pad,
        a.0.max(b.0) + pad + 1, a.1.max(b.1) + pad + 1);
    for area in hit {
        let b = area.expanded(32);
        bounds = BoxI::new(bounds.x0.min(b.x0), bounds.y0.min(b.y0),
            bounds.x1.max(b.x1), bounds.y1.max(b.y1));
    }
    bounds.as_tuple()
}

pub(super) fn bypass_budget(bounds:(i64,i64,i64,i64), base:u64) -> u64 {
    let (x,y,u,v)=bounds;
    base.max(((u-x)*(v-y)) as u64 * 4)
}

pub(crate) fn route(
    ctx: &LogisticsContext,
    avoid: &Tiles,
    solve: impl Fn(&Tiles, Option<(i64,&[BoxI])>) -> Result<Vec<Entity>>,
) -> Result<Vec<Entity>> {
    let direct = solve(avoid, None)?;
    let distance = span(&direct) - 1;
    let active=ctx.active_district_id();
    let (east,future)=ctx.with_snap(|s| {
        let east:Vec<_>=s.spatial.districts.iter().filter_map(|(id,d)|read(&d.metadata,id,Some(&active))).collect();
        (east,pending(s,None))
    }).unwrap_or_default();
    let initial=(!future.is_empty()&&!touches(&future,&direct)).then(||direct.clone());
    let path=choose(direct, &east, avoid, |av| solve(av, None))?;
    if let Some(clear)=initial.filter(|_|touches(&future,&path)) {return Ok(clear);}
    outside(path, &future, avoid, |av,hit| solve(av, Some((distance,hit))))
}
fn choose(
    direct: Vec<Entity>,
    regions: &[BoxI],
    avoid: &Tiles,
    solve: impl Fn(&Tiles) -> Result<Vec<Entity>>,
) -> Result<Vec<Entity>> {
    let hit: Vec<_> = regions
        .iter()
        .copied()
        .filter(|b| direct.iter().any(|e| b.contains_tile(e.tile())))
        .collect();
    if hit.is_empty() {
        return Ok(direct);
    }
    let base = span(&direct);
    let limit = base + 24.max(base / 5);
    for lanes in [false, true] {
        let mut av = avoid.clone();
        for &b in &hit {
            for x in b.x0..b.x1 {
                for y in b.y0..b.y1 {
                    if !lanes || !lane(b, (x, y)) {
                        av.insert((x, y));
                    }
                }
            }
        }
        crate::core::taskctl::checkpoint()?;
        let path = match solve(&av) {
            Ok(v) => v,
            Err(e) if super::mining::is_supply_err(&e) => continue,
            Err(e) => return Err(e),
        };
        if span(&path) > limit {
            continue;
        }
        if lanes {
            eprintln!("预留地 {hit:?} 外绕不可达或超过 {limit} 格，使用集中通道或地下段")
        }
        return Ok(path);
    }
    eprintln!("预留地 {hit:?} 常规通道不可达或超过 {limit} 格，保留原可行路径作为临时通道，起终点 {:?} {:?}",direct.first().map(Entity::tile),direct.last().map(Entity::tile));
    Ok(direct)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn orbit_reserves_the_entire_larger_lease_including_its_apron() {
        let origin = 130;
        let end = origin + width("bus-nauvis-orbit");
        assert_eq!(end - (origin - 12), 736);
        assert_eq!(end - 839, 15);
    }
    #[test]
    fn east_reserve_releases_only_an_idle_district() {
        let mut s = crate::world::WorldSnapshot::default();
        let bounds = BoxI::new(0,0,240,96);
        let mut metadata=Map::new();
        update(&mut metadata,true,bounds,12,&[]);
        s.spatial.districts.insert("bus".into(), crate::world::DistrictLease {
            district_id:"bus".into(), kind:"bus".into(), bounds, ports:vec![],
            allow_internal_traversal:true, metadata,
        });
        let mut plan=crate::world::Plan::new("p1","coal",1.);
        plan.district_id="bus".into();
        s.plans.insert("p1".into(),crate::world::PlanRecord{
            plan_id:"p1".into(),product:"coal".into(),rate:1.,status:"running".into(),plan,pending_hooks:vec![]
        });
        assert!(release_if_idle(&s,"bus","p2").is_none());
        assert!(!is_released(&s.spatial.districts["bus"].metadata));
        let changed=release_if_idle(&s,"bus","p1").unwrap();
        assert!(read(&changed.metadata,"bus",None).is_none());
        assert!(is_released(&changed.metadata));
        // No record at all, or a reserve that was used up, is not a release.
        assert!(!is_released(&Map::new()));
        let mut full=Map::new();
        update(&mut full,true,BoxI::new(0,0,700,96),12,&[]);
        assert!(read(&full,"bus",None).is_none() && !is_released(&full));
    }

    #[test]
    fn east_reserve_shrinks_and_exempts_owner() {
        let mut m = Map::new();
        let b = BoxI::new(-12, 0, 228, 96);
        update(&mut m, false, b, 0, &[]);
        assert!(m.is_empty());
        update(&mut m, true, b, 0, &[]);
        assert_eq!(read(&m, "d", None).unwrap().x1, 608);
        assert_eq!(read(&m, "d", Some("d")), None);
        update(
            &mut m,
            false,
            BoxI::new(-12, 0, 280, 96),
            0,
            &[BoxI::new(400, 20, 410, 22)],
        );
        assert_eq!(
            read(&m, "d", Some("other")),
            Some(BoxI::new(280, 0, 396, 96))
        );
        update(&mut m, false, BoxI::new(-12, 0, 410, 96), 0, &[]);
        assert!(read(&m, "d", None).is_none());
    }
    #[test]
    fn east_reserve_keeps_first_site_close() {
        let mut g = Grid::new(-50, -40, 300, 80);
        g.cells.fill(b'.');
        let a = nearby((10, 0), &g, (160, 20, 60), true, &[], true);
        assert!(a.0 < 10 && a.0 >= 4 && a.0 * a.0 + a.1 * a.1 <= 100);
    }
    fn line(x: i64) -> Vec<Entity> {
        [(-1, 5), (x, 5), (11, 5)]
            .into_iter()
            .map(|(x, y)| Entity::new("pipe", x, y, 1, 1, 0))
            .collect()
    }
    #[test]
    fn east_reserve_detour_budget_and_lanes() {
        let b = [BoxI::new(0, 0, 10, 10)];
        let empty = Tiles::default();
        let pick = |av: &Tiles| {
            Ok(if av.contains(&(1, 5)) {
                line(99)
            } else {
                line(1)
            })
        };
        assert_eq!(choose(line(6), &b, &empty, pick).unwrap()[1].x, 1);
        assert_eq!(
            choose(line(6), &b, &empty, |_| Ok(line(-2))).unwrap()[1].x,
            -2
        );
        assert_eq!(
            choose(line(6), &b, &empty, |_| Ok(line(99))).unwrap()[1].x,
            6
        );
        assert_eq!(choose(line(6), &[], &empty, |_| panic!()).unwrap()[1].x, 6);
    }
    #[test]
    fn stone_belt_bypasses_the_full_future_orbit_lease() {
        use crate::geometry::routers::belt_router::Router;
        use crate::geometry::templates::base::{S, N};
        let data = crate::rules::gamedata::bundled_space_age();
        let start = (387, 2);
        let goal = (117, 242);
        let future = [BoxI::new(-141, 63, 595, 159)];
        let direct = vec![
            Entity::new("transport-belt", 387, 2, 1, 1, S),
            Entity::new("transport-belt", 387, 80, 1, 1, S),
            Entity::new("transport-belt", 387, 287, 1, 1, S),
            Entity::new("transport-belt", 117, 287, 1, 1, N),
            Entity::new("transport-belt", 117, 242, 1, 1, N),
        ];
        let length = span(&direct) - 1;
        assert_eq!(length, 600);
        let path = outside(direct, &future, &Tiles::default(), |blocked,hit| {
            let search = |(x0,y0,x1,y1)| {
                let mut r = Router::new(&data,"transport-belt",&[],(x0,y0,x1-1,y1-1),blocked,true).unwrap();
                r.route(start, S, goal, S, super::super::mining::MAX_EXPAND)
            };
            // Even a clear map is disconnected in the previous 64-tile box.
            assert!(search((53,-62,452,307)).is_err());
            let result = search(bypass_bounds(start, goal, length, hit))
                .map_err(|_| super::super::mining::supply_err("no bypass"))?;
            Ok(result.entities)
        }).unwrap();
        assert!(!touches(&future, &path));
        assert_eq!(span(&path) - 1, 926);
    }

    #[test]
    fn short_coal_crossing_detours_round_the_full_military_reservation() {
        use crate::geometry::routers::belt_router::Router;
        use crate::geometry::templates::base::S;
        let data=crate::rules::gamedata::bundled_space_age();
        let start=(304,-2);
        let end=(304,98);
        let future=[BoxI::new(0,0,608,96),BoxI::new(900,0,1636,96)];
        let direct=(start.1..=end.1).map(|y|Entity::new("transport-belt",304,y,1,1,S)).collect();
        let path=outside(direct,&future,&Tiles::default(),|avoid,hit|{
            assert_eq!(hit,&future[..1]);
            let bounds=bypass_bounds(start,end,100,hit);
            let (x,y,u,v)=bounds;
            assert!(x<=-32 && u>=640 && u<900 && y<=-32 && v>=128);
            let mut r=Router::new(&data,"transport-belt",&[],(x,y,u-1,v-1),avoid,true).unwrap();
            let route=r.route(start,S,end,S,bypass_budget(bounds,1_200_000)).unwrap();
            Ok(route.entities)
        }).unwrap();
        assert!(!touches(&future,&path));
        assert!(path.iter().any(|e|e.x<0 || e.x>=608));
    }

    #[test]
    fn pending_site_prefers_a_long_bypass_before_crossing() {
        let future = [BoxI::new(0,0,10,10)];
        let picked=outside(line(6), &future,&Tiles::default(),|avoid,_| {
            assert!(avoid.contains(&(6,5)));
            Ok(line(99))
        }).unwrap();
        assert_eq!(picked[1].x,99);
        let fallback=outside(line(6),&future,&Tiles::default(),|_,_|Ok(line(4))).unwrap();
        assert_eq!(fallback[1].x,6);
    }
}
