//! Joint siting for the first Nauvis science and orbital districts.
//! Only sites are reserved. A district becomes real through the usual bus transaction.
use crate::core::{BoxI, Error, Json, Result, Tile};
use crate::geometry::templates::{
    base::{E, N, S, W},
    platform::{prepare_ground_supply, prepare_starter_ground_supply},
};
use crate::logistics::{
    base::pump_tile_ok,
    fluid::{self, FluidSupplier, CRUDE, MARGIN},
    reserve, LogisticsContext, Supplier,
};
use crate::perception::scanner::{is_free_ch, Grid};
use crate::rules::{gamedata::GameData, TechState};
use crate::world::{WorldStore, WorldTransaction};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

const BLUE: &str = "bus-nauvis-blue";
const MILITARY: &str = "bus-nauvis-military";
const ORBIT: &str = "bus-nauvis-orbit";
const IDS: [&str; 3] = [ORBIT, BLUE, MILITARY];
const RAW: [&str; 6] = [
    "iron-ore",
    "copper-ore",
    "coal",
    "stone",
    "crude-oil",
    "water",
];
type Rates = BTreeMap<String, f64>;
#[derive(Default)]
struct Sources {
    points: BTreeMap<String, Vec<Tile>>,
    fields: Vec<Field>,
}

struct Field {
    wells: Vec<Tile>,
    capacity: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct OilSupply {
    field: Tile,
    #[serde(default)]
    positions: Vec<Tile>,
    wells: usize,
    nearest: Tile,
    capacity: f64,
    reserved: f64,
}

fn oil_fields(wells: &[(i64, i64, f64)]) -> Vec<Field> {
    fluid::group_wells_by_proximity(wells, 64)
        .into_iter()
        .map(|group| Field {
            capacity: group.iter().map(|w| fluid::well_capacity(w.2)).sum(),
            wells: group.into_iter().map(|(x, y, _)| (x, y)).collect(),
        })
        .collect()
}

impl Sources {
    fn oil(&self, inlet: Tile, rate: f64) -> impl Iterator<Item = OilSupply> + '_ {
        let reserved = rate * MARGIN;
        self.fields
            .iter()
            .filter(move |f| f.capacity + 1e-9 >= reserved)
            .map(move |f| OilSupply {
                field: f.wells[0],
                positions: f.wells.clone(),
                wells: f.wells.len(),
                nearest: *f.wells.iter().min_by_key(|&&p| distance(p, inlet)).unwrap(),
                capacity: f.capacity,
                reserved,
            })
    }
}

#[cfg(test)]
impl<const N: usize> From<[(String, Vec<Tile>); N]> for Sources {
    fn from(v: [(String, Vec<Tile>); N]) -> Self {
        let mut points = BTreeMap::from(v);
        let wells = points
            .remove(CRUDE)
            .unwrap_or_default()
            .into_iter()
            .map(|(x, y)| (x, y, 600_000.))
            .collect::<Vec<_>>();
        Self {
            points,
            fields: oil_fields(&wells),
        }
    }
}

fn requirements(id: &str, data: &Arc<GameData>, tech: &TechState) -> Result<Rates> {
    use super::planning::forecast_inputs;
    let inputs = if id == ORBIT {
        let rocket = IndexMap::from([("rocket-part".into(), 0.15)]);
        let mut ports = forecast_inputs(data, tech, "electric-furnace", &rocket, None, false)?;
        let platform =
            if tech.techs.contains_key("space-platform") && tech.researched("space-platform") {
                prepare_ground_supply("science", 900., 10, "nauvis", data)?
            } else {
                prepare_starter_ground_supply("science", 900., 10, "nauvis")?
            };
        ports.extend(forecast_inputs(
            data,
            tech,
            "steel-furnace",
            &IndexMap::new(),
            Some(&platform),
            false,
        )?);
        ports
    } else {
        let (research, labs, furnace) = if id == BLUE {
            ("advanced-oil-processing", 2., "stone-furnace")
        } else {
            ("rocketry", 3., "electric-furnace")
        };
        let t = tech
            .techs
            .get(research)
            .filter(|t| t.seconds > 0. && !t.ingredients.is_empty())
            .ok_or_else(|| Error::Command(format!("缺少 {research} 研究消耗数据")))?;
        let lab = data
            .machine_of("lab")
            .map_or(1., |m| m.speed * m.science_drain);
        let goals = t
            .ingredients
            .iter()
            .map(|(pack, n)| (pack.clone(), labs * lab * n / t.seconds))
            .collect();
        forecast_inputs(data, tech, furnace, &goals, None, id == BLUE)?
    };
    let mut rates: Rates = RAW.into_iter().map(|k| (k.into(), 0.)).collect();
    for (item, rate) in inputs {
        if let Some(total) = rates.get_mut(&item) {
            *total += rate;
        }
    }
    Ok(rates)
}

fn sources(ctx: &LogisticsContext, center: Tile, grid: &Grid) -> Result<Sources> {
    let mut sup = Supplier::new(ctx.clone())?;
    let mut out = Sources::default();
    for item in RAW {
        let sites = match item {
            "water" => {
                // Keep one pump-compatible shore per half chunk.
                let mut shore = BTreeMap::new();
                for (i, &c) in grid.cells.iter().enumerate() {
                    if c != b'~' {
                        continue;
                    }
                    let x = grid.x0 + (i % grid.w) as i64;
                    let y = grid.y0 + (i / grid.w) as i64;
                    for (t, d) in [
                        ((x - 1, y), E),
                        ((x + 1, y), W),
                        ((x, y - 1), S),
                        ((x, y + 1), N),
                    ] {
                        if pump_tile_ok(grid, t, d) {
                            shore
                                .entry((x.div_euclid(16), y.div_euclid(16)))
                                .or_insert(t);
                        }
                    }
                }
                shore.into_values().collect()
            }
            CRUDE => {
                let wells = FluidSupplier::new(ctx.clone(), &mut sup).survey(center)?;
                out.fields = oil_fields(&wells);
                continue;
            }
            _ => sup
                .clusters(item, center, 768)?
                .iter()
                .filter_map(|c| {
                    Some((
                        c["center"]["x"].as_f64()?.round() as i64,
                        c["center"]["y"].as_f64()?.round() as i64,
                    ))
                })
                .collect(),
        };
        out.points.insert(item.into(), sites);
    }
    Ok(out)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Feed {
    source: Tile,
    inlet: Tile,
    rate: f64,
}

fn detour(a: Tile, b: Tile, rect: BoxI) -> i64 {
    // Coordinates of the rectangle are half-open; belt tiles are inclusive.
    let (x0, x1) = (a.0.min(b.0), a.0.max(b.0));
    let (y0, y1) = (a.1.min(b.1), a.1.max(b.1));
    let horizontal = |y| rect.y0 <= y && y < rect.y1 && x0 < rect.x1 && rect.x0 <= x1;
    let vertical = |x| rect.x0 <= x && x < rect.x1 && y0 < rect.y1 && rect.y0 <= y1;
    let xy = horizontal(a.1) || vertical(b.0);
    let yx = vertical(a.0) || horizontal(b.1);
    if !xy || !yx {
        return 0;
    }
    let around_x = 2 * (x0 - rect.x0 + 1).min(rect.x1 - x1).max(0);
    let around_y = 2 * (y0 - rect.y0 + 1).min(rect.y1 - y1).max(0);
    if y0 < rect.y0 && y1 >= rect.y1 {
        around_x
    } else if x0 < rect.x0 && x1 >= rect.x1 {
        around_y
    } else {
        // A source inside another lease must be approached from an edge.
        // Use the closest edge as a lower bound, not an infinite penalty.
        [a, b]
            .into_iter()
            .filter(|&p| rect.contains_tile(p))
            .map(|(x, y)| {
                (x - rect.x0 + 1)
                    .min(rect.x1 - x)
                    .min(y - rect.y0 + 1)
                    .min(rect.y1 - y)
            })
            .sum()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Site {
    origin: Tile,
    area: BoxI,
    dry_width: i64,
    #[serde(default)]
    checked_x_tiles: u32,
    cost: f64,
    distances: BTreeMap<String, i64>,
    #[serde(default)]
    oil: Option<OilSupply>,
    #[serde(default)]
    feeds: BTreeMap<String, Feed>,
    #[serde(default)]
    detour_cost: f64,
}

impl Site {
    fn source_inside(&self, area: BoxI) -> bool {
        self.feeds
            .iter()
            .any(|(item, f)| item != "water" && item != CRUDE && area.contains_tile(f.source))
            || self
                .oil
                .as_ref()
                .is_some_and(|o| o.positions.iter().any(|&p| area.contains_tile(p)))
    }

    fn surcharge(&self, other: &Site) -> f64 {
        self.feeds
            .values()
            .map(|f| f.rate * detour(f.source, f.inlet, other.area) as f64)
            .sum()
    }
}

fn distance(a: Tile, b: Tile) -> i64 {
    (a.0 - b.0).abs() + (a.1 - b.1).abs()
}

fn site(id: &str, at: Tile, width: i64, main: Tile, rates: &Rates, sources: &Sources) -> Site {
    let (x, y) = at;
    let area = BoxI::new(x - 12, y - 36, x + reserve::width(id), y + 60);
    let middle = (x + width / 2, y);
    let bus = distance(middle, main);
    let mut distances = BTreeMap::from([("bus-main".into(), bus)]);
    let mut cost = 0.;
    let mut oil = None;
    let mut feeds = BTreeMap::new();
    for (item, rate) in rates {
        if *rate <= 0. {
            continue;
        }
        // The orbital refinery is the first module. Other lines draw along the bus.
        let inlet = if id == ORBIT && item == "crude-oil" {
            at
        } else {
            middle
        };
        let source = if item == CRUDE {
            let selected = sources
                .oil(inlet, *rate)
                .min_by_key(|f| distance(f.nearest, inlet))
                .expect("oil capacity checked before enumerating origins");
            let tile = selected.nearest;
            oil = Some(selected);
            tile
        } else {
            *sources.points[item]
                .iter()
                .min_by_key(|&&p| distance(p, inlet))
                .expect("surveyed source")
        };
        feeds.insert(
            item.clone(),
            Feed {
                source,
                inlet,
                rate: *rate,
            },
        );
        let d = distance(source, inlet);
        distances.insert(item.clone(), d);
        cost += rate * (d + bus) as f64;
    }
    Site {
        origin: at,
        area,
        dry_width: width,
        checked_x_tiles: 0,
        cost,
        distances,
        oil,
        feeds,
        detour_cost: 0.,
    }
}

// Across the three completed Nauvis ledgers the maximum eastern boundary
// minus origin was 368 / 339 / 709. Check another 8 tiles, but leave the
// rest of the soft reserve available for later expansion with landfill.
fn checked_east(id: &str) -> usize {
    (match id {
        BLUE => 368,
        MILITARY => 339,
        ORBIT => 709,
        _ => 0,
    }) + 8
}

// Completed C1 old_end ledger, checked against C1 new_end, C2 new,
// C3 old and both B3 endings. Use the widest sequence (p6 starts
// with 9 instead of 6); depths are the maximum module heights.
const P6: &[i64] = &[
    9, 6, 8, 11, 6, 8, 11, 11, 8, 11, 11, 11, 6, 11, 15, 11, 11, 8, 8, 2, 7, 11, 15, 11, 5, 15, 8,
];
const P10: &[i64] = &[
    7, 7, 8, 15, 7, 8, 13, 11, 8, 11, 11, 15, 7, 13, 8, 2, 15, 7, 11, 13, 15, 15, 12,
];
const P11: &[i64] = &[
    6, 6, 6, 13, 15, 4, 13, 15, 8, 8, 2, 7, 7, 15, 5, 5, 7, 7, 7, 13, 15, 5, 8, 9, 9, 9, 9, 13,
];
const P12: &[i64] = &[
    6, 11, 15, 8, 11, 15, 8, 4, 4, 8, 2, 7, 11, 15, 11, 9, 15, 5, 8, 9, 11, 11, 9, 11, 6,
];

struct Expansion {
    bus: crate::geometry::bus_layout::BusState,
    widths: &'static [i64],
    depth: usize,
    clean: usize,
    rows: Vec<i64>,
    lease: i64,
}

impl Expansion {
    fn new(id: &str) -> Self {
        let (widths, depth, lanes) = match id {
            BLUE => (P6, 10, 21),
            MILITARY => (P10, 9, 18),
            ORBIT => (P11, 30, 30),
            _ => unreachable!(),
        };
        let bus = crate::geometry::bus_layout::BusState::new(0, 0);
        let geom = bus.geom();
        let clean = super::district::projected_end(&bus, widths) as usize;
        Self {
            bus,
            widths,
            depth,
            clean,
            rows: (0..lanes).map(|k| geom.lane_row(k)).collect(),
            lease: reserve::width(id),
        }
    }
    // Only the initial batch carries these lanes. A yellow underground
    // belt bridges four water tiles. Cliff detours are handled per lane.
    fn crosses_water(&self, plain: &Plain, x: usize, y: usize) -> bool {
        let right = (x + self.clean).min(plain.stride - 1);
        self.rows.iter().any(|&dy| {
            let Some(row) = y.checked_add_signed(dy as isize) else {
                return true;
            };
            let offset = (row + 1) * plain.stride;
            right > x + 4 && plain.long_water[offset + right] != plain.long_water[offset + x + 4]
        })
    }
    fn fits(&self, plain: &Plain, x: usize, y: usize) -> bool {
        use super::district::{project_batch, MAX_DETOUR};
        if self.crosses_water(plain, x, y) {
            return false;
        }
        let top = y + self.bus.geom().slot_y() as usize;
        let end = (x + self.clean + MAX_DETOUR as usize + 1).min(plain.stride - 1);
        let start = x + 4;
        // With both technologies locked, ground() is exactly the union
        // of unfillable_spans and cliff_spans. Use vertical prefix counts
        // to group consecutive blocked columns without building tile BOMs.
        let mut spans = Vec::new();
        let mut left = None;
        let a = top * plain.stride;
        let b = (top + self.depth) * plain.stride;
        if plain.ground[b + end] + plain.ground[a + start]
            == plain.ground[b + start] + plain.ground[a + end]
        {
            return true; // even the two clean orbital batches fit in 724
        }
        for i in start..=end {
            let blocked = i < end
                && plain.ground[b + i + 1] + plain.ground[a + i]
                    != plain.ground[b + i] + plain.ground[a + i + 1];
            if blocked {
                left.get_or_insert(i);
            } else if let Some(l) = left.take() {
                spans.push(((l - x) as i64, (i - x) as i64));
            }
        }
        let mut occupied = Vec::with_capacity(self.widths.len() + P12.len());
        let right = project_batch(&self.bus, &mut occupied, self.widths, &spans);
        if right > self.clean as i64 + MAX_DETOUR {
            return false;
        }
        // planning::check_room uses lease_east for platform supply. All
        // six histories completed the landfill prerequisite before p12.
        let finish = if self.widths == P11 {
            project_batch(&self.bus, &mut occupied, P12, &[])
        } else {
            right
        };
        finish <= self.lease
    }
}

// A summed-area table makes testing a full strip independent of its length.
struct Plain {
    stride: usize,
    blocked: Vec<u32>,
    ground: Vec<u32>,
    long_water: Vec<u32>,
    unknown: Vec<u32>,
}

impl Plain {
    fn new(g: &Grid) -> Self {
        let stride = g.w + 1;
        let mut blocked = vec![0; stride * (g.h + 1)];
        let mut ground = vec![0; blocked.len()];
        let mut long_water = vec![0; blocked.len()];
        let mut unknown = vec![0; blocked.len()];
        for (j, row) in g.cells.chunks_exact(g.w).enumerate() {
            let (mut locked, mut xs, mut run) = (0, 0, 0);
            let mut count = 0;
            for (i, &cell) in row.iter().enumerate() {
                locked += u32::from(super::terrain::ground(cell as char));
                run = if cell == b'~' { run + 1 } else { 0 };
                xs += u32::from(cell == b'X');
                let k = (j + 1) * stride + i + 1;
                ground[k] = ground[k - stride] + locked;
                long_water[k] = long_water[k - 1] + u32::from(run > 4);
                unknown[k] = unknown[k - stride] + xs;
                count += u32::from(!is_free_ch(cell));
                blocked[(j + 1) * stride + i + 1] = blocked[j * stride + i + 1] + count;
            }
        }
        Self {
            stride,
            blocked,
            ground,
            long_water,
            unknown,
        }
    }
    fn count(&self, table: &[u32], x: usize, y: usize, east: usize) -> u32 {
        let left = x.saturating_sub(12);
        let right = (x + east).min(self.stride - 1);
        let i = y * self.stride;
        let j = i + 96 * self.stride;
        table[j + right] + table[i + left] - table[i + right] - table[j + left]
    }
    fn free(&self, x: usize, y: usize, w: usize) -> bool {
        let i = y * self.stride + x;
        let j = i + 96 * self.stride;
        self.blocked[j + w] + self.blocked[i] == self.blocked[i + w] + self.blocked[j]
    }
}

fn candidates(
    id: &str,
    survey: &Survey,
    cap_oil: bool,
    obstacles: &[BoxI],
    main: Tile,
    rates: &Rates,
    width: usize,
) -> Result<Vec<Site>> {
    let Survey {
        grid,
        plain,
        sources,
        existing,
    } = survey;
    let eligible = |s: &Site| {
        (!cap_oil || s.distances.get(CRUDE).is_none_or(|&d| d <= 400))
            && !existing.iter().any(|&b| s.source_inside(b))
    };
    let mut best: BTreeMap<Tile, Site> = BTreeMap::new();
    if grid.h < 96 || grid.w < width {
        return Ok(vec![]);
    }
    let east = checked_east(id);
    let expansion = Expansion::new(id);
    // The extra scan is for the expansion check only. Preserve the original
    // search range for the origin and the initial dry strip.
    let lo = (main.0 - 1024 - grid.x0).max(0) as usize;
    let hi = (main.0 + 1024 - grid.x0).max(0) as usize;
    if hi.min(grid.w) < width + lo {
        return Ok(vec![]);
    }
    // A strip can end exactly at a cliff. Sampling just one residue modulo
    // four misses legal origins, including both sites in the old blue save.
    for j in 0..=grid.h - 96 {
        if j % 64 == 0 {
            crate::core::taskctl::checkpoint()?;
        }
        for i in lo..=hi.min(grid.w) - width {
            if !plain.free(i, j, width) {
                continue;
            }
            let x = grid.x0 + i as i64;
            let y = grid.y0 + j as i64 + 36;
            let lease = BoxI::new(x - 12, y - 36, x + reserve::width(id), y + 60).expanded(4);
            if obstacles.iter().any(|b| b.overlaps(&lease)) {
                continue;
            }
            let key = (x.div_euclid(32), y.div_euclid(32));
            let trial = site(id, (x, y), width as i64, main, rates, sources);
            if !eligible(&trial) {
                continue;
            }
            if best.get(&key).is_none_or(|s| trial.cost < s.cost) {
                if !expansion.fits(plain, i, j + 36) {
                    continue;
                }
                let mut trial = trial;
                trial.checked_x_tiles = plain.count(&plain.unknown, i, j, east);
                best.insert(key, trial);
            }
        }
    }
    let mut options = vec![];
    for s in best.into_values() {
        // Retain alternate fields: the nearest two reservations may not fit together.
        if let Some(first) = &s.oil {
            let inlet = if id == ORBIT {
                s.origin
            } else {
                (s.origin.0 + s.dry_width / 2, s.origin.1)
            };
            for alt in sources
                .oil(inlet, rates[CRUDE])
                .filter(|f| f.field != first.field)
            {
                let mut other = s.clone();
                let d = distance(inlet, alt.nearest);
                other.cost += rates[CRUDE] * (d - s.distances[CRUDE]) as f64;
                other.distances.insert(CRUDE.into(), d);
                other.feeds.get_mut(CRUDE).unwrap().source = alt.nearest;
                other.oil = Some(alt);
                if eligible(&other) {
                    options.push(other);
                }
            }
        }
        options.push(s);
    }
    options.sort_by(|a, b| a.cost.total_cmp(&b.cost).then(a.origin.cmp(&b.origin)));
    Ok(options)
}

fn choose(groups: &[Vec<Site>]) -> Option<Vec<Site>> {
    fn visit<'a>(
        groups: &'a [Vec<Site>],
        picked: &mut Vec<&'a Site>,
        cost: f64,
        best: &mut Option<(f64, Vec<Site>)>,
    ) {
        let Some((group, rest)) = groups.split_first() else {
            *best = Some((cost, picked.iter().map(|s| (*s).clone()).collect()));
            return;
        };
        for s in group {
            if best.as_ref().is_some_and(|v| cost + s.cost >= v.0) {
                break;
            }
            if picked.iter().any(|p| {
                p.area.expanded(4).overlaps(&s.area)
                    || p.source_inside(s.area)
                    || s.source_inside(p.area)
            }) {
                continue;
            }
            if let Some(oil) = &s.oil {
                let used: f64 = picked
                    .iter()
                    .filter_map(|p| p.oil.as_ref())
                    .filter(|p| p.field == oil.field)
                    .map(|p| p.reserved)
                    .sum();
                if used + oil.reserved > oil.capacity + 1e-9 {
                    continue;
                }
            }
            let extra: f64 = picked.iter().map(|p| p.surcharge(s) + s.surcharge(p)).sum();
            let next = cost + s.cost + extra;
            if best.as_ref().is_some_and(|v| next >= v.0) {
                continue;
            }
            picked.push(s);
            visit(rest, picked, next, best);
            picked.pop();
        }
    }
    let mut best = None;
    visit(groups, &mut vec![], 0., &mut best);
    best.map(|(_, mut sites)| {
        for i in 0..sites.len() {
            let extra = sites
                .iter()
                .enumerate()
                .filter(|(j, _)| i != *j)
                .map(|(_, other)| sites[i].surcharge(other))
                .sum::<f64>();
            sites[i].detour_cost = extra;
            sites[i].cost += extra;
        }
        sites
    })
}

fn invalid(
    id: &str,
    site: &Site,
    obstacles: &[BoxI],
    scan: impl FnOnce(BoxI) -> Result<Grid>,
) -> Result<Option<String>> {
    if let Some(b) = obstacles.iter().find(|b| b.overlaps(&site.area)) {
        return Ok(Some(format!("预留地有新增占用 {b:?}")));
    }
    let (x, y) = site.origin;
    let expansion = Expansion::new(id);
    let east = (expansion.clean as i64 + super::district::MAX_DETOUR + 1).max(site.dry_width);
    let north = expansion.rows.last().copied().unwrap_or_default().min(-36);
    let g = scan(BoxI::new(x - 12, y + north, x + east, y + 60))?;
    let plain = Plain::new(&g);
    let i = (x - g.x0) as usize;
    let j = (y - g.y0) as usize;
    if !plain.free(i, j - 36, site.dry_width as usize) {
        return Ok(Some("起步地带出现建筑或不可用地形".into()));
    }
    Ok((!expansion.fits(&plain, i, j)).then(|| "模块绕行、总线跨水或东扩超出可用范围".into()))
}

struct Survey {
    existing: Vec<BoxI>,
    grid: Grid,
    plain: Plain,
    sources: Sources,
}

impl Survey {
    fn scan(ctx: &LogisticsContext, main: Tile) -> Result<Self> {
        let (x, y) = main;
        // Include the western apron and enough eastern padding for the
        // narrowest (160 tile) strip, even at the last searchable origin.
        let grid = ctx.scan_grid(
            x - 1024 - 12,
            y - 1024,
            x + 1024 + checked_east(ORBIT) as i64 - 160,
            y + 1024,
        )?;
        let mut inner = Grid::new(x - 1024, y - 1024, x + 1024, y + 1024);
        for (row, src) in inner
            .cells
            .chunks_exact_mut(2048)
            .zip(grid.cells.chunks_exact(grid.w))
        {
            row.copy_from_slice(&src[12..2060]);
        }
        let sources = sources(ctx, main, &inner)?;
        let plain = Plain::new(&grid);
        Ok(Self {
            existing: ctx
                .with_snap(|s| reserve::leases(s, None))
                .unwrap_or_default(),
            grid,
            plain,
            sources,
        })
    }
}

fn solve(
    ctx: &LogisticsContext,
    main: Tile,
    ids: &[&str],
    obstacles: &[BoxI],
    survey: &Survey,
) -> Result<Json> {
    let mut rates = BTreeMap::new();
    for &id in ids {
        let r = requirements(id, &ctx.data(), &ctx.tech())?;
        for (item, rate) in &r {
            if *rate <= 0. {
                continue;
            }
            if item == CRUDE {
                if survey.sources.oil(main, *rate).next().is_none() {
                    return Err(Error::Command(format!(
                        "没有可用油田满足 {id} 的 {:.2}/s 预留量",
                        rate * MARGIN
                    )));
                }
            } else if survey.sources.points[item].is_empty() {
                return Err(Error::Command(format!(
                    "无法规划 {id}，扫描范围内没有 {item} 供应点"
                )));
            }
        }
        rates.insert(id, r);
    }
    pick_sites(main, ids, obstacles, survey, &rates)
}

fn dry_penalty(widest: usize, width: usize) -> f64 {
    (widest - width) as f64 * 10.
}

fn pick_sites(
    main: Tile,
    ids: &[&str],
    obstacles: &[BoxI],
    survey: &Survey,
    rates: &BTreeMap<&str, Rates>,
) -> Result<Json> {
    let widths = |id: &str| match id {
        ORBIT => [696, 640, 420, 300, 160],
        BLUE => [368, 300, 300, 300, 160],
        _ => [340, 300, 300, 300, 160],
    };
    let mut bins = BTreeMap::new();
    let mut oil_limit = false;
    for &id in ids {
        let tiers = widths(id);
        let mut capped = id == ORBIT && rates[id].get(CRUDE).is_some_and(|&v| v > 0.);
        loop {
            let mut any = false;
            for (index, &width) in tiers.iter().enumerate() {
                if tiers[..index].contains(&width) {
                    continue;
                }
                let mut options =
                    candidates(id, survey, capped, obstacles, main, &rates[id], width)?;
                any |= !options.is_empty();
                for s in &mut options {
                    s.cost += dry_penalty(tiers[0], width);
                }
                bins.insert((id, width), options);
            }
            if capped && !any {
                capped = false;
                continue;
            }
            oil_limit |= capped;
            break;
        }
    }
    let mut attempts = vec![];
    let mut best: Option<(f64, usize, Vec<Site>)> = None;
    for rank in 0..5 {
        let groups: Vec<_> = ids
            .iter()
            .map(|&id| bins[&(id, widths(id)[rank])].clone())
            .collect();
        let counts: BTreeMap<_, _> = ids
            .iter()
            .zip(&groups)
            .map(|(&id, options)| {
                let n = options
                    .iter()
                    .map(|s| s.origin)
                    .collect::<std::collections::BTreeSet<_>>()
                    .len();
                (id, n)
            })
            .collect();
        let picks = if groups.iter().any(Vec::is_empty) {
            None
        } else {
            choose(&groups)
        };
        let total = picks
            .as_ref()
            .map(|v| v.iter().map(|s| s.cost).sum::<f64>());
        attempts.push(json!({"rank":rank,"candidates":counts,"cost":total}));
        if let (Some(cost), Some(sites)) = (total, picks) {
            if best.as_ref().is_none_or(|b| cost < b.0) {
                best = Some((cost, rank, sites));
            }
        }
    }
    if let Some((total, rank, picks)) = best {
        let sites: BTreeMap<_, _> = ids.iter().copied().zip(picks).collect();
        return Ok(json!({"main":main,"rates":rates,"sites":sites,"cost":total,
            "candidate_counts":attempts[rank]["candidates"],"rank":rank,"attempts":attempts,
            "orbit_oil_limit":oil_limit.then_some(400)}));
    }
    Err(Error::Command(format!(
        "没有能同时容纳 {ids:?} 及东扩范围的母星区域，逐档候选 {}",
        Json::Array(attempts)
    )))
}

fn select_or_replan(
    previous: Option<&Json>,
    id: &str,
    obstacles: &[BoxI],
    scan: impl FnOnce(BoxI) -> Result<Grid>,
    replan: impl FnOnce() -> Result<Json>,
) -> Result<(Option<Tile>, Option<Json>)> {
    let known = IDS.contains(&id);
    let reason = if let Some(p) = previous {
        if !known {
            return Ok((None, None));
        }
        match serde_json::from_value::<Site>(p["sites"][id].clone()) {
            Ok(s)
                if s.area
                    == BoxI::new(
                        s.origin.0 - 12,
                        s.origin.1 - 36,
                        s.origin.0 + reserve::width(id),
                        s.origin.1 + 60,
                    )
                    && (1..=reserve::width(id)).contains(&s.dry_width) =>
            {
                match invalid(id, &s, obstacles, scan)? {
                    None => return Ok((Some(s.origin), None)),
                    Some(why) => why,
                }
            }
            _ => format!("{id} 规划缺失或范围已失效"),
        }
    } else {
        "首次统一规划未建工业区".into()
    };
    let started = std::time::Instant::now();
    let mut plan = replan()?;
    plan["elapsed_s"] = json!(started.elapsed().as_secs_f64());
    let mut history = previous
        .and_then(|p| p["history"].as_array())
        .cloned()
        .unwrap_or_default();
    if let Some(changes) = plan["transitions"].as_array() {
        history.extend(changes.iter().cloned());
    }
    history.push(json!({"trigger":id,"reason":reason,"level":plan["level"],"sites":plan["sites"],"cost":plan["cost"],"rates":plan["rates"],"elapsed_s":plan["elapsed_s"],"rank":plan["rank"],"attempts":plan["attempts"]}));
    plan["history"] = Json::Array(history);
    let at = if known && plan["level"] != 3 {
        Some(serde_json::from_value(plan["sites"][id]["origin"].clone())?)
    } else {
        None
    };
    Ok((at, Some(plan)))
}

pub(super) fn origin(
    ctx: &LogisticsContext,
    store: &WorldStore,
    surface: &str,
    id: &str,
) -> Result<Option<Tile>> {
    let (main, remaining, previous, obstacles) = store.with_snapshot(Some(surface), |s| {
        let main = s.spatial.districts.get("bus-main").map(|d| {
            let (x, y) = d.bounds.center();
            (x.round() as i64, y.round() as i64)
        });
        let remaining: Vec<_> = IDS
            .into_iter()
            .filter(|&key| !s.spatial.districts.contains_key(key))
            .collect();
        (
            main,
            remaining,
            s.district_data.get(reserve::PLAN).cloned(),
            reserve::fixed_obstacles(s, id),
        )
    })?;
    let Some(main) = main else { return Ok(None) };
    if remaining.is_empty() || (IDS.contains(&id) && !remaining.contains(&id)) {
        return Ok(None);
    }
    let (at, update) = select_or_replan(
        previous.as_ref(),
        id,
        &obstacles,
        |b| ctx.scan_grid(b.x0, b.y0, b.x1, b.y1),
        || {
            let survey = Survey::scan(ctx, main)?;
            with_fallback(id, &remaining, |ids| {
                solve(ctx, main, ids, &obstacles, &survey)
            })
        },
    )?;
    if let Some(plan) = update {
        let mut tx = WorldTransaction::new(format!("plan_districts:{id}"));
        tx.expected_district_data
            .insert(reserve::PLAN.into(), previous);
        tx.district_data_updates.insert(reserve::PLAN.into(), plan);
        store.commit_tx(&tx, Some(surface))?;
    }
    Ok(at)
}

fn with_fallback(
    id: &str,
    remaining: &[&str],
    mut attempt: impl FnMut(&[&str]) -> Result<Json>,
) -> Result<Json> {
    let mut transitions = Vec::new();
    for (level, ids) in [(1, remaining), (2, std::slice::from_ref(&id))] {
        match attempt(ids) {
            Ok(mut plan) => {
                plan["level"] = json!(level);
                plan["transitions"] = Json::Array(transitions);
                return Ok(plan);
            }
            Err(err)
                if err.is_command()
                    || err.is_named("SolverError")
                    || matches!(err, Error::Value(_)) =>
            {
                crate::core::taskctl::checkpoint()?;
                transitions
                    .push(json!({"trigger":id,"from":level,"to":level+1,"reason":err.to_string()}));
                if level == 1 && !IDS.contains(&id) {
                    transitions.push(json!({"trigger":id,"from":2,"to":3,"reason":"未知工业区没有配方目标，采用就近选址"}));
                    break;
                }
            }
            Err(err) => return Err(err),
        }
    }
    // Clear stale soft sites before district::init calls auto_origin. Fixed
    // leases and east extensions are still checked by creation_obstacles.
    Ok(json!({"level":3,"transitions":transitions,"sites":{},"rates":{}}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::solver::{self, SolveRequest};

    #[test]
    fn fallback_keeps_only_current_site_and_records_joint_failure() {
        let (_, _, current, _) = fixture();
        let (at, plan) = select_or_replan(
            None,
            MILITARY,
            &[],
            |_| unreachable!(),
            || {
                with_fallback(MILITARY, &[ORBIT, MILITARY], |ids| {
                    if ids.len() > 1 {
                        return Err(Error::Command("待建区互相重叠".into()));
                    }
                    assert_eq!(ids, [MILITARY]);
                    Ok(json!({"sites":{(MILITARY):current}}))
                })
            },
        )
        .unwrap();
        let plan = plan.unwrap();
        assert_eq!(plan["level"], 2);
        assert_eq!(at, Some(current.origin));
        assert_eq!(plan["sites"].as_object().unwrap().len(), 1);
        assert_eq!(plan["history"][0]["to"], 2);
        assert_eq!(plan["history"][0]["reason"], "待建区互相重叠");
    }

    #[test]
    fn fallback_releases_stale_sites_before_nearest_with_both_reasons() {
        let (near, _, _, _) = fixture();
        let previous = json!({"sites":{(ORBIT):near},"history":[{"reason":"旧规划"}]});
        let (at, plan) = select_or_replan(
            Some(&previous),
            MILITARY,
            &[],
            |_| unreachable!(),
            || {
                with_fallback(MILITARY, &[ORBIT, MILITARY], |ids| {
                    Err(Error::Command(if ids.len() == 2 {
                        "组合不可用".into()
                    } else {
                        "当前区缺少资源数据".into()
                    }))
                })
            },
        )
        .unwrap();
        let plan = plan.unwrap();
        assert_eq!(at, None);
        assert_eq!(plan["level"], 3);
        assert_eq!(plan["sites"], json!({}));
        assert_eq!(plan["history"][1]["to"], 2);
        assert_eq!(plan["history"][1]["reason"], "组合不可用");
        assert_eq!(plan["history"][2]["to"], 3);
        assert_eq!(plan["history"][2]["reason"], "当前区缺少资源数据");
        assert!(with_fallback(ORBIT, &[ORBIT], |_| Err(Error::Rcon("断线".into()))).is_err());
    }

    #[test]
    fn old_blue_joint_plan_finds_both_300_tile_strips_off_the_sample_grid() {
        let mut grid = Grid::new(43, -901, 843, -597);
        // Buildings bound each initial strip; the module band beyond it has no cliffs.
        grid.cells.fill(b'B');
        for (x, y) in [(84, -721), (130, -833)] {
            for yy in y - 36..y + 60 {
                let i = (yy - grid.y0) as usize * grid.w + (x - grid.x0) as usize;
                grid.cells[i..i + 300].fill(b'.');
            }
        }
        let survey = Survey {
            existing: vec![],
            plain: Plain::new(&grid),
            grid,
            sources: Sources::from([
                ("crude-oil".into(), vec![(130, -900)]),
                ("stone".into(), vec![(234, -721)]),
            ]),
        };
        let rates = BTreeMap::from([
            (ORBIT, Rates::from([("crude-oil".into(), 10.)])),
            (MILITARY, Rates::from([("stone".into(), 1.)])),
        ]);
        let p = pick_sites((87, -77), &[ORBIT, MILITARY], &[], &survey, &rates).unwrap();
        assert_eq!(p["rank"], 3);
        assert_eq!(p["sites"][ORBIT]["origin"], json!([130, -833]));
        assert_eq!(p["sites"][MILITARY]["origin"], json!([84, -721]));
        assert_eq!(p["sites"][ORBIT]["area"]["x1"], 854);
    }
    #[test]
    fn orbital_demand_excludes_the_nearest_single_well() {
        // The scanner recorded the other eight wells as one aggregate.
        // Its nearest known built well is (1090,-688).
        let src = Sources {
            fields: oil_fields(&[
                (-189, -193, 322737.),
                (1077, -685, 392076.),
                (1079, -706, 407741.),
                (1090, -688, 5072938.),
            ]),
            ..Sources::default()
        };
        let rates = Rates::from([(CRUDE.into(), 46.794872)]);
        let s = site(ORBIT, (33, -708), 300, (87, -77), &rates, &src);
        let oil = s.oil.unwrap();
        assert_eq!(oil.field, (1077, -685));
        assert!(oil.capacity >= oil.reserved);
        assert_eq!(s.distances[CRUDE], 1048);
    }

    fn extension_grid() -> Grid {
        let mut grid = Grid::new(-12, -36, 450, 60);
        grid.cells.fill(b'B');
        for row in grid.cells.chunks_exact_mut(grid.w) {
            row[12..312].fill(b'.');
        }
        grid
    }

    fn blue_candidates(grid: Grid) -> Vec<Site> {
        let survey = Survey {
            plain: Plain::new(&grid),
            grid,
            sources: Sources::default(),
            existing: vec![],
        };
        candidates(BLUE, &survey, false, &[], (0, 0), &Rates::new(), 300).unwrap()
    }

    #[test]
    fn long_module_cliff_excludes_site() {
        let mut g = extension_grid();
        let row = 42 * g.w;
        g.cells[row + 312..row + 386].fill(b'X');
        assert!(blue_candidates(g).is_empty());
    }

    #[test]
    fn off_slot_water_and_short_detours_are_allowed() {
        let mut g = extension_grid();
        let row = 60 * g.w;
        g.cells[row + 312..row + 412].fill(b'~');
        g.cells[42 * g.w + 328] = b'~';
        assert_eq!(blue_candidates(g.clone()).len(), 1);
        let row = 35 * g.w;
        g.cells[row + 312..row + 316].fill(b'~');
        assert_eq!(blue_candidates(g.clone()).len(), 1);
        g.cells[row + 316] = b'~';
        assert!(blue_candidates(g).is_empty());
    }

    #[test]
    fn reuse_projects_the_same_modules() {
        let mut g = extension_grid();
        let place = blue_candidates(g.clone()).pop().unwrap();
        let row = 60 * g.w;
        g.cells[row + 312..row + 412].fill(b'~');
        assert!(invalid(BLUE, &place, &[], |_| Ok(g.clone()))
            .unwrap()
            .is_none());
        let row = 51 * g.w;
        g.cells[row + 312..row + 386].fill(b'X');
        assert!(invalid(BLUE, &place, &[], |_| Ok(g)).unwrap().is_some());
    }

    #[test]
    fn orbital_short_trunk_beats_two_wide_sites() {
        let mut grid = Grid::new(-940, -220, 321, 244);
        grid.cells.fill(b'B');
        // A 666-wide strip spans exactly two origin buckets at width 640.
        for (x, y, w) in [(-345, 184, 666), (-903, -171, 300)] {
            for yy in y - 36..y + 60 {
                let i = (yy - grid.y0) as usize * grid.w + (x - grid.x0) as usize;
                grid.cells[i..i + w].fill(b'.');
            }
        }
        let mut survey = Survey {
            plain: Plain::new(&grid),
            grid,
            existing: vec![],
            sources: Sources {
                fields: oil_fields(&[(-903, -403, 5_400_000.), (-345, 585, 5_400_000.)]),
                ..Default::default()
            },
        };
        let r = Rates::from([(CRUDE.into(), 48.183761)]);
        let main = (87, -77);
        let wide = candidates(ORBIT, &survey, false, &[], main, &r, 640).unwrap();
        assert_eq!(
            wide.iter()
                .map(|s| s.origin)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            2
        );
        let rates = BTreeMap::from([(ORBIT, r)]);
        let plan = pick_sites(main, &[ORBIT], &[], &survey, &rates).unwrap();
        assert_eq!(plan["rank"], 3);
        assert_eq!(plan["sites"][ORBIT]["distances"][CRUDE], 232);
        assert_eq!(plan["attempts"].as_array().unwrap().len(), 5);
        survey.sources.fields = oil_fields(&[(800, 184, 5_400_000.)]);
        let far = pick_sites(main, &[ORBIT], &[], &survey, &rates).unwrap();
        assert!(far["orbit_oil_limit"].is_null());
    }

    #[test]
    fn dry_strip_penalty_keeps_the_wider_near_tie() {
        let mut grid = Grid::new(0, -8, 640, 96);
        grid.cells.fill(b'.');
        let survey = Survey {
            plain: Plain::new(&grid),
            grid,
            existing: vec![],
            sources: Sources::from([("iron-ore".into(), vec![(150, 36)])]),
        };
        let rates = BTreeMap::from([(ORBIT, Rates::from([("iron-ore".into(), 1.)]))]);
        let p = pick_sites((150, 36), &[ORBIT], &[], &survey, &rates).unwrap();
        assert_eq!(p["rank"], 1);
        assert_eq!(p["cost"], 900.);
    }

    #[test]
    fn another_district_cannot_cover_even_the_unused_well_or_mine() {
        let mut src = Sources::from([(CRUDE.into(), vec![(0, 0), (2, 10)])]);
        src.fields = oil_fields(&[(0, 0, 500000.), (2, 10, 300000.)]);
        let a = site(
            BLUE,
            (-150, -200),
            300,
            (0, 0),
            &Rates::from([(CRUDE.into(), 5.)]),
            &src,
        );
        let b = site(
            MILITARY,
            (0, 46),
            300,
            (0, 0),
            &Rates::new(),
            &Sources::default(),
        );
        assert!(!b.area.contains_tile(a.oil.as_ref().unwrap().nearest));
        assert!(choose(&[vec![a], vec![b.clone()]]).is_none());
        let mine = site(
            BLUE,
            (-150, -200),
            300,
            (0, 0),
            &Rates::from([("coal".into(), 1.)]),
            &Sources::from([("coal".into(), vec![(2, 10)])]),
        );
        assert!(choose(&[vec![b], vec![mine]]).is_none());
    }

    #[test]
    fn shared_field_must_cover_both_reservations() {
        let src = Sources {
            fields: oil_fields(&[(0, -100, 1_800_000.), (500, 200, 600_000.)]),
            ..Sources::default()
        };
        let orbit = site(
            ORBIT,
            (0, 0),
            300,
            (0, 0),
            &Rates::from([(CRUDE.into(), 48.)]),
            &src,
        );
        let blue = |x| {
            site(
                BLUE,
                (x, 200),
                300,
                (0, 0),
                &Rates::from([(CRUDE.into(), 5.)]),
                &src,
            )
        };
        let a = blue(-150);
        let b = blue(350);
        assert!(choose(&[vec![orbit.clone()], vec![a.clone()]]).is_none());
        let p = choose(&[vec![orbit], vec![a, b]]).unwrap();
        assert_eq!(p[1].oil.as_ref().unwrap().field, (500, 200));
    }

    #[test]
    fn stone_source_south_of_orbit_requires_a_detour_charge() {
        let orbit = site(
            ORBIT,
            (-129, 99),
            420,
            (87, -77),
            &Rates::new(),
            &Sources::default(),
        );
        let src = Sources::from([("stone".into(), vec![(387, 2)])]);
        let military = |y| {
            site(
                MILITARY,
                (-153, y),
                300,
                (87, -77),
                &Rates::from([("stone".into(), 2.5)]),
                &src,
            )
        };
        let south = military(227);
        assert_eq!(detour((387, 2), (117, 242), orbit.area), 416);
        assert_eq!(detour((387, 2), (595, 242), orbit.area), 0);
        assert_eq!(detour((117, 242), (387, 2), orbit.area), 416);
        let only = choose(&[vec![orbit.clone()], vec![south.clone()]]).unwrap();
        // The dry strip midpoint (-3,227) can skirt the west edge in
        // 278 extra steps. The actual stone port above needs 416 via the east.
        assert_eq!(only[1].detour_cost, 278. * 2.5);
        let north = military(-351);
        assert!(south.cost < north.cost && north.cost < only[1].cost);
        let best = choose(&[vec![south, north], vec![orbit]]).unwrap();
        assert_eq!(best[0].origin, (-153, -351));
        assert_eq!(best[0].detour_cost, 0.);
    }

    fn fixture() -> (Site, Site, Site, Site) {
        let main = (87, -77);
        let oil = Sources::from([(
            "crude-oil".into(),
            vec![(-190, -194), (-720, -239), (-1308, 762)],
        )]);
        let orbit = |at| {
            site(
                ORBIT,
                at,
                696,
                main,
                &Rates::from([("crude-oil".into(), 10.)]),
                &oil,
            )
        };
        let military = |at| {
            site(
                MILITARY,
                at,
                340,
                main,
                &Rates::from([("iron-ore".into(), 1.)]),
                &Sources::from([("iron-ore".into(), vec![(0, -150)])]),
            )
        };
        (
            orbit((-257, -248)),
            orbit((-992, 405)),
            military((-258, -255)),
            military((-989, -228)),
        )
    }

    #[test]
    fn earlier_military_cannot_take_the_orbital_strip() {
        let (near, far, first, west) = fixture();
        let picks = choose(&[vec![first.clone(), west.clone()], vec![near.clone(), far]]).unwrap();
        assert_eq!(picks[0].origin, west.origin);
        let mut snapshot = crate::world::WorldSnapshot::default();
        snapshot.district_data.insert(
            reserve::PLAN.into(),
            json!({"sites":{(MILITARY):picks[0],(ORBIT):picks[1]}}),
        );
        let blockers = reserve::creation_obstacles(&snapshot, MILITARY);
        assert!(blockers.contains(&near.area));
        assert!(blockers
            .iter()
            .any(|b| b.overlaps(&BoxI::new(-270, -291, 81, -195))));
        assert!(!blockers.contains(&west.area));
        assert!(reserve::creation_obstacles(&snapshot, "bus-unknown").contains(&west.area));
    }

    #[test]
    fn joint_plan_shortens_the_first_come_oil_distance() {
        let (near, far, first, west) = fixture();
        let picks = choose(&[vec![first.clone(), west], vec![near, far.clone()]]).unwrap();
        assert!(picks[1].distances["crude-oil"] < far.distances["crude-oil"]);
        assert!(picks[0].cost > first.cost);
        let plan = json!({"sites":{(MILITARY):picks[0],(ORBIT):picks[1]}});
        let (at, update) = select_or_replan(
            Some(&plan),
            MILITARY,
            &[],
            |b| {
                let mut g = Grid::new(b.x0, b.y0, b.x1, b.y1);
                g.cells.fill(b'.');
                Ok(g)
            },
            || panic!("valid plan must not move"),
        )
        .unwrap();
        assert_eq!(at, Some(picks[0].origin));
        assert!(update.is_none());
    }

    #[test]
    fn coal_belt_touching_the_north_edge_keeps_the_military_site() {
        let planned = site(
            MILITARY,
            (169, -475),
            300,
            (87, -77),
            &Rates::new(),
            &Sources::default(),
        );
        let plan = json!({"sites":{(MILITARY):planned}});
        let belt = BoxI::new(328, -512, 370, -511);
        let (at, update) = select_or_replan(
            Some(&plan),
            MILITARY,
            &[belt],
            |b| {
                let mut grid = Grid::new(b.x0, b.y0, b.x1, b.y1);
                grid.cells.fill(b'.');
                Ok(grid)
            },
            || panic!("outside the half-open lease"),
        )
        .unwrap();
        assert_eq!(at, Some((169, -475)));
        assert!(update.is_none());
        let (_, update) = select_or_replan(
            Some(&plan),
            MILITARY,
            &[BoxI::new(328, -511, 370, -510)],
            |_| panic!("inside lease"),
            || Ok(plan.clone()),
        )
        .unwrap();
        let updated = update.unwrap();
        assert!(updated["history"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("328"));
        assert!(updated["history"][0]["elapsed_s"].is_number());
    }

    #[test]
    fn occupied_site_replans_only_remaining_districts_and_records_why() {
        let (near, far, _, _) = fixture();
        let plan = json!({"sites":{(ORBIT):near},"history":[{"reason":"初始"}]});
        let occupied = BoxI::new(350, -260, 354, -255);
        let (at, update) = select_or_replan(
            Some(&plan),
            ORBIT,
            &[occupied],
            |_| panic!("known obstruction"),
            || Ok(json!({"sites":{(ORBIT):far}})),
        )
        .unwrap();
        assert_eq!(at, Some(far.origin));
        let record = update.unwrap();
        assert!(record["history"][1]["reason"]
            .as_str()
            .unwrap()
            .contains("350"));
        assert_eq!(record["sites"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn plan_uses_recipe_flows_including_platform_cargo() {
        let data = crate::rules::gamedata::bundled_space_age();
        let tech = TechState::from_export(
            &json!({
                "advanced-oil-processing":{"s":30,"i":[["automation-science-pack",1],["logistic-science-pack",1],["chemical-science-pack",1]]},
                "rocketry":{"s":15,"i":[["automation-science-pack",1],["logistic-science-pack",1],["military-science-pack",1]]},
                "space-platform":{"r":false}
            }),
            &json!({}),
        );
        let orbit = requirements(ORBIT, &data, &tech).unwrap();
        let blue = requirements(BLUE, &data, &tech).unwrap();
        let military = requirements(MILITARY, &data, &tech).unwrap();
        for (key, rates) in [("blue", &blue), ("military", &military), ("orbit", &orbit)] {
            println!("forecast {key} {rates:?}");
        }
        for (rates, actual) in [
            (&blue, [1.875, 1.25, 0.37, 0., 5.555556, 0.5]),
            (&military, [3.125, 1.875, 1., 2.5, 0., 0.]),
            (&orbit, [13.125, 11.25, 1.31, 0., 48.183761, 65.683761]),
        ] {
            for (key, expected) in RAW.into_iter().zip(actual) {
                assert!((rates[key] - expected).abs() < 1e-5, "{key}: {rates:?}");
            }
        }
        assert!(orbit["crude-oil"] > blue["crude-oil"] && blue["crude-oil"] > 0.);
        assert!(military["stone"] > 0. && military["iron-ore"] > 0.);
        let mut rocket = SolveRequest::new("rocket-part", 0.15);
        rocket.surface = Some("nauvis".into());
        rocket.use_sa_machines = false;
        let bare = solver::solve_closed_oil(&rocket, &data).unwrap();
        assert!(orbit["copper-ore"] > bare.raw_inputs["copper-ore"]);
    }
}
