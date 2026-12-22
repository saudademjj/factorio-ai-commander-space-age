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
const SCIENCE: &str = "bus-nauvis-late-science";
const UTILITY: &str = "bus-nauvis-late-utility";
mod cost;
mod distance;
mod pipe_cost;
const CORE: [&str; 3] = [BLUE, MILITARY, ORBIT];
// Placed after the core sites are settled, so they never move those.
const LATE: [&str; 2] = [SCIENCE, UTILITY];
pub(super) const IDS: [&str; 5] = [BLUE, MILITARY, ORBIT, SCIENCE, UTILITY];
fn peers(id: &str) -> &'static [&'static str] {
    if LATE.contains(&id) { &LATE } else { &CORE }
}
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
    amounts: BTreeMap<(String, Tile), u64>,
    bounds: BTreeMap<(String, Tile), BoxI>,
    book: Option<cost::Book>,
    ports: BTreeMap<String, cost::Ports>,
    shore: Option<pipe_cost::Shore>,
    // West end of the orbital bus, where both late science belts arrive.
    packs: Option<Tile>,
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
    // Parent loads already include their branches. Charging each child
    // separately would reserve the same part of a mixed belt twice.
    fn account_for_existing(&mut self, data: &IndexMap<String, Json>) {
        let mut used = BTreeMap::new();
        for (key, rows) in data {
            if !key.starts_with("_logistics_supply:") {
                continue;
            }
            let Some(rows) = rows.as_object() else {
                continue;
            };
            for row in rows.values() {
                let Some(mines) = row["mines"].as_array() else {
                    continue;
                };
                let Some(feeds) = row["feeds"].as_object() else {
                    continue;
                };
                for (item, feed) in feeds {
                    let Some(mine) = crate::logistics::ore::current(mines, item) else {
                        continue;
                    };
                    if !feed["parent"].is_null() {
                        continue;
                    }
                    let Some(load) = feed["load"].as_f64() else {
                        continue;
                    };
                    let Some(source) = crate::logistics::ore::Source::mine(mine, load) else {
                        continue;
                    };
                    let nearest = self
                        .bounds
                        .iter()
                        .filter(|((name, _), b)| name == item && source.matches(**b, 16, 64.))
                        .min_by_key(|((_, p), _)| distance(*p, source.point));
                    if let Some((key, _)) = nearest {
                        *used.entry(key.clone()).or_insert(0.) += load;
                    }
                }
            }
        }
        for (k, rate) in used {
            if let Some(n) = self.amounts.get_mut(&k) {
                *n = n.saturating_sub(cost::reserve_for(rate))
            }
        }
    }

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
            ..Self::default()
        }
    }
}

#[cfg(test)]
fn requirements(id: &str, data: &Arc<GameData>, tech: &TechState) -> Result<Rates> {
    Ok(forecast(id, data, tech)?.0)
}

fn forecast(id: &str, data: &Arc<GameData>, tech: &TechState) -> Result<(Rates, cost::Ports)> {
    let mut platform_start = usize::MAX;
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
        platform_start = ports.len();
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
        if LATE.contains(&id) {
            let pack = if id == SCIENCE { "production-science-pack" } else { "utility-science-pack" };
            let goals = IndexMap::from([(pack.into(), 0.5)]);
            return Ok(split_inputs(
                id,
                forecast_inputs(data, tech, "electric-furnace", &goals, None, false)?,
                usize::MAX,
            ));
        }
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
    Ok(split_inputs(id, inputs, platform_start))
}

fn split_inputs(
    id: &str,
    inputs: Vec<(String, f64, String)>,
    platform_start: usize,
) -> (Rates, cost::Ports) {
    let mut rates: Rates = RAW.into_iter().map(|k| (k.into(), 0.)).collect();
    let mut ports = cost::Ports::new();
    for (i, (item, rate, member)) in inputs.into_iter().enumerate() {
        if let Some(total) = rates.get_mut(&item) {
            *total += rate;
            cost::add_ports(&mut ports, id, &item, rate, i >= platform_start, &member);
        }
    }
    (rates, ports)
}

fn sources(ctx: &LogisticsContext, center: Tile, grid: &Grid) -> Result<Sources> {
    let mut sup = Supplier::new(ctx.clone())?;
    let mut out = Sources::default();
    for item in RAW {
        let sites = match item {
            "water" => {
                let mut shore = Vec::new();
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
                            shore.push(t);
                        }
                    }
                }
                shore
            }
            CRUDE => {
                let wells = FluidSupplier::new(ctx.clone(), &mut sup).survey(center)?;
                out.fields = oil_fields(&wells);
                continue;
            }
            _ => crate::core::utils::lua_list(
                &ctx.bridge().call(
                    "scan_resources",
                    json!({
                     "surface":ctx.surface(), "center":{"x":center.0,"y":center.1},
                     "radius":1024, "district_survey":true, "names":[item], "limit":64
                    }),
                )?["clusters"],
            )
            .iter()
            .filter_map(|c| {
                let center = (
                    c["center"]["x"].as_f64()?.round() as i64,
                    c["center"]["y"].as_f64()?.round() as i64,
                );
                let amount = c["amount"].as_u64()?;
                let [l, t, r, b]: [i64; 4] = serde_json::from_value(c["box"].clone()).ok()?;
                let key = (item.to_owned(), center);
                out.amounts.insert(key.clone(), amount);
                out.bounds.insert(key, BoxI::new(l, t, r, b));
                Some(center)
            })
            .collect(),
        };
        out.points.insert(item.into(), sites);
    }
    Ok(out)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Feed {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    members: Vec<String>,
    #[serde(default)]
    platform: bool,
    source: Tile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cluster_box: Option<BoxI>,
    inlet: Tile,
    rate: f64,
    #[serde(default)]
    quote: Option<cost::Choice>,
    #[serde(skip)]
    alternatives: Vec<cost::Choice>,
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
    #[serde(default)]
    anchors: Vec<Tile>,
    #[serde(default)]
    direct: bool,
    #[serde(default)]
    wire: u16,
    #[serde(default, skip_serializing_if = "no_belt")]
    pack_belt: i64,
}

// These start with their refineries, so crude enters at the west end.
fn refines_first(id: &str) -> bool {
    id == ORBIT || LATE.contains(&id)
}

fn no_belt(n: &i64) -> bool {
    *n == 0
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
            .map(|f| {
                f.quote.as_ref().map_or(1, |q| q.lines) as f64
                    * detour(f.source, f.inlet, other.area) as f64
            })
            .sum()
    }
}

fn distance(a: Tile, b: Tile) -> i64 {
    (a.0 - b.0).abs() + (a.1 - b.1).abs()
}

#[cfg(test)]
fn site(id: &str, at: Tile, width: i64, _main: Tile, rates: &Rates, sources: &Sources) -> Site {
    priced(id, at, width, rates, sources, None).unwrap()
}

fn priced(
    id: &str,
    at: Tile,
    width: i64,
    rates: &Rates,
    sources: &Sources,
    field: Option<Tile>,
) -> Option<Site> {
    let (x, y) = at;
    let area = BoxI::new(x - 12, y - 36, x + reserve::width(id), y + 60);
    let (wire, anchors) = match &sources.book {
        Some(book) => book.connect(id, at)?,
        None => (0, vec![]),
    };
    let mut s = Site {
        origin: at,
        area,
        dry_width: width,
        checked_x_tiles: 0,
        cost: 0.1 * wire as f64,
        distances: BTreeMap::new(),
        oil: None,
        feeds: BTreeMap::new(),
        detour_cost: 0.,
        anchors,
        direct: sources.book.is_none(),
        wire,
        pack_belt: 0,
    };
    for (item, &rate) in rates {
        if rate <= 0. {
            continue;
        }
        if let Some(book) = sources
            .book
            .as_ref()
            .filter(|_| item != CRUDE && item != "water")
        {
            let mut ports = &sources.ports[id][item][..];
            let mut index = 0;
            while !ports.is_empty() {
                let n = 1 + ports[1..].iter().take_while(|p| p.join_previous).count();
                let (root, rest) = ports.split_at(n);
                let rate = root.iter().map(|p| p.rate).sum();
                let mut options = book.quote(sources, at, item, rate, root, None);
                let first = options.first()?.clone();
                options.remove(0);
                let inlet = (x + root[0].at.0, y + root[0].at.1);
                let key = format!("{item}#{index}");
                s.distances
                    .insert(key.clone(), distance(first.source, inlet));
                s.cost += first.price();
                s.feeds.insert(
                    key,
                    Feed {
                        members: root.iter().map(|p| p.member.clone()).collect(),
                        platform: root[0].platform,
                        source: first.source,
                        cluster_box: first.cluster_box,
                        inlet,
                        rate,
                        quote: Some(first),
                        alternatives: options,
                    },
                );
                index += 1;
                ports = rest;
            }
            continue;
        }
        let mut inlet = if refines_first(id) && item == CRUDE {
            at
        } else {
            (x + width / 2, y)
        };
        let mut alternatives = vec![];
        let mut oil_field = field;
        let mut quote = None;
        if let Some(book) = &sources.book {
            let ports = &sources.ports[id][item];
            inlet = (x + ports[0].at.0, y + ports[0].at.1);
            let mut choices = book.quote(sources, at, item, rate, ports, field);
            let first = choices.first()?.clone();
            if item == CRUDE {
                oil_field = Some(first.source)
            }
            if first.amount.is_some() {
                choices.remove(0);
                alternatives = choices
            }
            quote = Some(first);
        }
        let source = if item == CRUDE {
            let selected = sources
                .oil(inlet, rate)
                .filter(|o| oil_field.is_none_or(|k| k == o.field))
                .min_by_key(|o| distance(o.nearest, inlet))?;
            let nearest = selected.nearest;
            s.oil = Some(selected);
            nearest
        } else if let Some(q) = quote.as_ref().filter(|q| q.amount.is_some()) {
            q.source
        } else if item == "water" && sources.book.is_some() {
            // Resolve the individual water root only for retained candidates.
            inlet
        } else {
            *sources.points[item]
                .iter()
                .min_by_key(|&&p| distance(p, inlet))?
        };
        let d = distance(source, inlet);
        s.cost += quote.as_ref().map_or(d as f64, cost::Choice::price);
        s.distances.insert(item.clone(), d);
        s.feeds.insert(
            item.clone(),
            Feed {
                members: vec![],
                platform: false,
                source,
                cluster_box: sources.bounds.get(&(item.clone(), source)).copied(),
                inlet,
                rate,
                quote,
                alternatives,
            },
        );
    }
    if let Some(goal) = sources.packs.filter(|_| LATE.contains(&id)) {
        s.pack_belt = distance((x + pack_exit(id), y), goal);
        s.cost += s.pack_belt as f64;
    }
    s.allocate(&[]).then_some(s)
}

// A group may be the only consumer that fits a small field. Backtrack if
// assigning the cheapest source to an earlier group strands a later one.
fn resource(key: &str) -> &str {
    key.split_once('#').map_or(key, |p| p.0)
}
impl Site {
    fn allocate(&mut self, picked: &[Site]) -> bool {
        // Rebase before reassigning with additional districts. Every
        // incremental price in the branch bound must be non-negative.
        for (key, f) in &mut self.feeds {
            let Some(q) = f.quote.as_mut() else { continue };
            if let Some(alt) = f.alternatives.iter_mut().min_by_key(|c| c.price() as u64) {
                if alt.price() < q.price() {
                    self.cost += alt.price() - q.price();
                    std::mem::swap(alt, q);
                    f.source = q.source;
                    f.cluster_box = q.cluster_box;
                    self.distances
                        .insert(key.clone(), distance(f.inlet, q.source));
                }
            }
        }
        let groups: Vec<_> = self
            .feeds
            .iter()
            .filter(|(_, f)| f.quote.as_ref().is_some_and(|q| q.amount.is_some()))
            .collect();
        if groups.is_empty() {
            return true;
        }
        type Group<'a> = (&'a String, &'a Feed);
        fn assign<'a>(
            groups: &[Group<'a>],
            picked: &[Site],
            chosen: &mut Vec<&'a cost::Choice>,
            price: f64,
            best: &mut Option<(f64, Vec<&'a cost::Choice>)>,
        ) {
            if best.as_ref().is_some_and(|b| price >= b.0) {
                return;
            }
            let n = chosen.len();
            if n == groups.len() {
                *best = Some((price, chosen.clone()));
                return;
            }
            let (key, f) = groups[n];
            let item = resource(key);
            let q = f.quote.as_ref().unwrap();
            for alt in std::iter::once(q).chain(&f.alternatives) {
                if picked.iter().any(|s| s.area.contains_tile(alt.source)) {
                    continue;
                }
                let used = picked
                    .iter()
                    .flat_map(|s| &s.feeds)
                    .filter(|(k, v)| resource(k) == item && v.source == alt.source)
                    .map(|(_, v)| v.rate)
                    .sum::<f64>()
                    + chosen
                        .iter()
                        .zip(groups)
                        .filter(|(v, (k, _))| resource(k) == item && v.source == alt.source)
                        .map(|(_, (_, g))| g.rate)
                        .sum::<f64>();
                if !alt.fits(used + f.rate) {
                    continue;
                }
                chosen.push(alt);
                assign(
                    groups,
                    picked,
                    chosen,
                    price + alt.price() - q.price(),
                    best,
                );
                chosen.pop();
                if best.as_ref().is_some_and(|b| b.0 <= 0.) {
                    return;
                }
            }
        }
        let mut best = None;
        assign(&groups, picked, &mut Vec::new(), 0., &mut best);
        let Some((delta, chosen)) = best else {
            return false;
        };
        let changes: Vec<_> = groups
            .iter()
            .zip(chosen)
            .filter(|((_, f), q)| f.source != q.source)
            .map(|((k, _), q)| ((*k).clone(), q.clone()))
            .collect();
        self.cost += delta;
        for (key, q) in changes {
            let f = self.feeds.get_mut(&key).unwrap();
            f.source = q.source;
            f.cluster_box = q.cluster_box;
            f.alternatives.retain(|v| v.source != q.source);
            f.alternatives.push(f.quote.replace(q).unwrap());
            self.distances.insert(key, distance(f.inlet, f.source));
        }
        true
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
        SCIENCE => 340,
        UTILITY => 493,
        _ => 0,
    }) + 8
}

// Completed C1 old_end ledger, checked against C1 new_end, C2 new,
// C3 old and both B3 endings. Use the widest sequence (p6 starts
// with 9 instead of 6); depths are the maximum module heights.
// Gear and cable modules are left out and their consumers take the
// widths of the direct modules that replaced them.
const P6: &[i64] = &[
    9, 6, 8, 6, 11, 8, 8, 7, 11, 6, 11, 11, 8, 8, 2, 7, 9, 15, 9, 5, 15, 8,
];
const P10: &[i64] = &[
    7, 7, 13, 7, 13, 8, 8, 7, 15, 7, 13, 8, 2, 15, 7, 11, 13, 15, 15, 12,
];
const P11: &[i64] = &[
    6, 6, 6, 13, 4, 13, 13, 8, 8, 2, 7, 7, 14, 5, 5, 7, 7, 7, 13, 15, 5, 8, 9, 9, 9, 9, 13,
];
const P12: &[i64] = &[
    6, 11, 8, 11, 8, 4, 4, 8, 2, 7, 9, 15, 9, 9, 8, 5, 8, 9, 11, 11, 9, 11, 6,
];

// Late districts, from the first completed purple and yellow ledgers.
const P14: &[i64] = &[
    6, 6, 13, 15, 4, 13, 13, 15, 15, 4, 4, 2, 7, 7, 15, 15, 13, 13, 2, 15, 13, 15, 15,
];
const P15: &[i64] = &[
    6, 6, 6, 13, 13, 15, 8, 13, 13, 15, 4, 4, 4, 4, 8, 2, 7, 7, 15, 13, 14, 9, 9, 9, 15, 5, 8, 9,
    9, 15, 9, 9, 9, 9, 9, 15,
];
// Where the finished packs leave the bus, relative to its origin.
fn pack_exit(id: &str) -> i64 {
    if id == SCIENCE { 317 } else { 470 }
}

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
            BLUE => (P6, 10, 16),
            MILITARY => (P10, 9, 15),
            ORBIT => (P11, 30, 27),
            SCIENCE => (P14, 39, 16),
            UTILITY => (P15, 36, 18),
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
    let eligible = |s: &Site| !existing.iter().any(|&b| s.source_inside(b));
    let mut best: BTreeMap<(Tile, bool), Site> = BTreeMap::new();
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
            if !cost::in_radius(
                main,
                (x, y),
                id,
                sources.book.as_ref().and_then(|b| b.radius),
            ) {
                continue;
            }
            let Some(mut trial) = priced(id, (x, y), width as i64, rates, sources, None) else {
                continue;
            };
            if !eligible(&trial) {
                continue;
            }
            // Keep both a direct connection and a potentially cheaper relay.
            if let Some(book) = &sources.book {
                trial.direct = book.direct(&trial);
                if id == BLUE && !trial.direct {
                    continue;
                }
            }
            let key = (key, trial.direct);
            if best.get(&key).is_none_or(|s| trial.cost < s.cost) {
                if !expansion.fits(plain, i, j + 36) {
                    continue;
                }
                trial.checked_x_tiles = plain.count(&plain.unknown, i, j, east);
                best.insert(key, trial);
            }
        }
    }
    let mut options = vec![];
    for s in best.into_values() {
        // Retain alternate fields: the nearest two reservations may not fit together.
        if let Some(first) = &s.oil {
            let inlet = if refines_first(id) {
                s.origin
            } else {
                (s.origin.0 + s.dry_width / 2, s.origin.1)
            };
            for alt in sources
                .oil(inlet, rates[CRUDE])
                .filter(|f| f.field != first.field)
            {
                let Some(mut other) =
                    priced(id, s.origin, s.dry_width, rates, sources, Some(alt.field))
                else {
                    continue;
                };
                other.direct = s.direct;
                other.checked_x_tiles = s.checked_x_tiles;
                if eligible(&other) {
                    options.push(other);
                }
            }
        }
        options.push(s);
    }
    finalize_options(&mut options, sources);
    Ok(options)
}

fn finalize_options(options: &mut [Site], sources: &Sources) {
    for option in options.iter_mut() {
        if let Some(f) = option.feeds.get_mut("water") {
            if let Some(&tap) = sources.points["water"]
                .iter()
                .min_by_key(|&&p| distance(p, f.inlet))
            {
                f.source = tap;
                if let Some(q) = &mut f.quote {
                    q.source = tap;
                }
                option
                    .distances
                    .insert("water".into(), distance(tap, f.inlet));
            }
        }
    }
    options.sort_by(|a, b| a.cost.total_cmp(&b.cost).then(a.origin.cmp(&b.origin)));
}

fn choose(groups: &[Vec<Site>]) -> Option<Vec<Site>> {
    fn visit(
        groups: &[Vec<Site>],
        picked: &mut Vec<Site>,
        cost: f64,
        best: &mut Option<(f64, Vec<Site>)>,
    ) {
        let Some((group, rest)) = groups.split_first() else {
            if best.as_ref().is_none_or(|v| cost < v.0) {
                *best = Some((cost, picked.clone()))
            }
            return;
        };
        let floor = rest
            .iter()
            .map(|g| g.first().map_or(f64::INFINITY, |v| v.cost))
            .sum::<f64>();
        for s in group {
            if best.as_ref().is_some_and(|v| cost + s.cost + floor >= v.0) {
                break;
            }
            if picked
                .iter()
                .any(|p| p.area.expanded(4).overlaps(&s.area) || p.source_inside(s.area))
            {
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
            if !s.direct && !picked.iter().any(|p| cost::reaches(&s.anchors, &p.anchors)) {
                continue;
            }
            let mut s = s.clone();
            if !s.allocate(picked) || picked.iter().any(|p| s.source_inside(p.area)) {
                continue;
            }
            let extra: f64 = picked
                .iter()
                .map(|p| p.surcharge(&s) + s.surcharge(p))
                .sum();
            let next = cost + s.cost + extra;
            if best.as_ref().is_some_and(|v| next + floor >= v.0) {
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
    // A covered root must leave the pool before pricing. Rejecting its
    // winning site afterwards would discard all viable second choices.
    fn price_distances(&mut self, roots: Vec<Tile>, radius: Option<f64>) -> Result<()> {
        for (item, points) in &mut self.sources.points {
            if item != "water" {
                points.retain(|&p| !self.existing.iter().any(|b| b.contains_tile(p)));
            }
        }
        self.sources.book = Some(cost::Book::new(&self.grid, &self.sources, roots, radius)?);
        Ok(())
    }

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
        let mut sources = sources(ctx, main, &inner)?;
        sources.shore = Some(pipe_cost::Shore::scan(&grid, |b| {
            ctx.scan_grid(b.x0, b.y0, b.x1, b.y1)
        })?);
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

fn prepare_rates<'a>(
    ctx: &LogisticsContext,
    ids: &[&'a str],
    survey: &mut Survey,
) -> Result<BTreeMap<&'a str, Rates>> {
    let mut rates = BTreeMap::new();
    for &id in ids {
        let (r, ports) = forecast(id, &ctx.data(), &ctx.tech())?;
        survey.sources.ports.insert(id.to_owned(), ports);
        for (item, rate) in &r {
            if *rate <= 0. {
                continue;
            }
            if item == CRUDE {
                if survey.sources.oil((0, 0), *rate).next().is_none() {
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
    Ok(rates)
}

fn pick_sites(
    main: Tile,
    ids: &[&str],
    obstacles: &[BoxI],
    survey: &Survey,
    rates: &BTreeMap<&str, Rates>,
    held: &BTreeMap<&str, Site>,
) -> Result<Json> {
    let widths = |id: &str| match id {
        ORBIT => [696, 640, 420, 300, 160],
        UTILITY => [496, 420, 360, 300, 160],
        BLUE => [368, 300, 300, 300, 160],
        _ => [340, 300, 300, 300, 160],
    };
    let clock = std::time::Instant::now();
    let mut bins = BTreeMap::new();
    for &id in ids {
        let tiers = widths(id);
        if let Some(site) = held.get(id) {
            bins.extend(tiers.map(|width| ((id, width), vec![site.clone()])));
            continue;
        }
        for (index, &width) in tiers.iter().enumerate() {
            if tiers[..index].contains(&width) {
                continue;
            }
            let options = candidates(id, survey, obstacles, main, &rates[id], width)?;
            bins.insert((id, width), options);
        }
    }
    let mut attempts = vec![];
    let mut finalists = vec![];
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
        if let Some(sites) = picks {
            // Keep one feasible challenger for each district with fluids.
            // Removing a single winner preserves joint ore/relay constraints.
            if survey.sources.book.is_some() {
                for (i, s) in sites
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.feeds.contains_key("water"))
                {
                    let mut alternate = groups.clone();
                    alternate[i].retain(|a| a.origin != s.origin);
                    if let Some(next) = choose(&alternate) {
                        finalists.push((rank, next));
                    }
                }
            }
            finalists.push((rank, sites));
        }
    }
    let coarse_s = clock.elapsed().as_secs_f64();
    let fine = std::time::Instant::now();
    let best = pipe_cost::rank(ids, survey, finalists)?;
    if let Some((total, rank, picks, detail)) = best {
        let sites: BTreeMap<_, _> = ids.iter().copied().zip(picks).collect();
        return Ok(json!({"main":main,"rates":rates,"sites":sites,"cost":total,
            "candidate_counts":attempts[rank]["candidates"],"rank":rank,"attempts":attempts,
            "orbit_oil_limit":null,"pipe_estimate":detail,
            "coarse_s":coarse_s,"fine_s":fine.elapsed().as_secs_f64()}));
    }
    Err(Error::Command(format!(
        "没有能同时容纳 {ids:?} 及东扩范围的母星区域，逐档候选 {}",
        Json::Array(attempts)
    )))
}

// Hold origins fixed, but recompute the price, source reservations and
// relay order on exactly the survey used for the unrestricted search.
fn reprice(
    previous: Option<&Json>,
    main: Tile,
    ids: &[&str],
    obstacles: &[BoxI],
    survey: &Survey,
    rates: &BTreeMap<&str, Rates>,
) -> std::result::Result<Json, String> {
    let p = previous.ok_or("首次统一规划未建工业区")?;
    let src = &survey.sources;
    let grid = &survey.grid;
    let mut groups = Vec::new();
    for &id in ids {
        let defect = || format!("{id} 规划缺失或范围已失效");
        let old: Site = serde_json::from_value(p["sites"][id].clone()).map_err(|_| defect())?;
        let (x, y) = old.origin;
        if !(grid.x0 + 12..grid.x1).contains(&x)
            || !(grid.y0 + 36..=grid.y1 - 60).contains(&y)
            || !(1..=reserve::width(id)).contains(&old.dry_width)
            || old.area != BoxI::new(x - 12, y - 36, x + reserve::width(id), y + 60)
            || !cost::in_radius(
                main,
                old.origin,
                id,
                src.book.as_ref().and_then(|b| b.radius),
            )
        {
            return Err(defect());
        }
        if let Some(why) = invalid(id, &old, obstacles, |b| {
            let mut g = Grid::new(b.x0, b.y0, b.x1, b.y1);
            for (n, c) in g.cells.iter_mut().enumerate() {
                *c = grid.at((b.x0 + (n % g.w) as i64, b.y0 + (n / g.w) as i64));
            }
            Ok(g)
        })
        .map_err(|e| e.to_string())?
        {
            return Err(format!("{id} {why}"));
        }
        let r = &rates[id];
        let fields: Vec<_> = match r.get(CRUDE).filter(|&&v| v > 0.) {
            Some(&rate) => src.oil(old.origin, rate).map(|o| Some(o.field)).collect(),
            None => vec![None],
        };
        let mut options = vec![];
        for field in fields {
            let Some(mut s) = priced(id, old.origin, old.dry_width, r, src, field) else {
                continue;
            };
            s.direct = src.book.as_ref().is_none_or(|b| b.direct(&s));
            if survey.existing.iter().any(|&b| s.source_inside(b)) {
                continue;
            }
            s.checked_x_tiles = survey.plain.count(
                &survey.plain.unknown,
                (x - grid.x0) as usize,
                (y - 36 - grid.y0) as usize,
                checked_east(id),
            );
            options.push(s);
        }
        if options.is_empty() {
            return Err(format!("{id} 无可达且满足50小时储量或油田产能的替代源"));
        }
        finalize_options(&mut options, src);
        groups.push(options);
    }
    for (i, group) in groups.iter().enumerate() {
        let s = &group[0];
        if !s.direct
            && !groups[..i]
                .iter()
                .any(|g| cost::reaches(&s.anchors, &g[0].anchors))
        {
            return Err(format!("{} 接电距离超过 {} 格", ids[i], cost::GAP));
        }
    }
    let picks = choose(&groups).ok_or("旧址组合冲突或矿簇50小时累计储量、油田产能不足")?;
    let (cost, _, picks, detail) = pipe_cost::rank(ids, survey, vec![(0, picks)])
        .map_err(|e| e.to_string())?
        .ok_or("旧址流体接入不可达")?;
    let sites: BTreeMap<_, _> = ids.iter().copied().zip(picks).collect();
    Ok(
        json!({"level":1,"main":main,"rates":rates,"sites":sites,"cost":cost,"rank":p["rank"],"pipe_estimate":detail}),
    )
}

fn select_or_replan(
    previous: Option<&Json>,
    id: &str,
    old: std::result::Result<Json, String>,
    replan: impl FnOnce() -> Result<Json>,
) -> Result<(Option<Tile>, Option<Json>)> {
    if !IDS.contains(&id) {
        return Ok((None, None));
    }
    let new = match replan() {
        Ok(p) => p,
        Err(e) if old.is_ok() => {
            crate::core::taskctl::checkpoint()?;
            json!({"level":3,"failure":e.to_string()})
        }
        Err(e) => return Err(e),
    };
    let old_cost = old.as_ref().ok().and_then(|p| p["cost"].as_f64());
    let new_cost = new["cost"].as_f64().filter(|_| new["level"] == 1);
    let delta = old_cost.zip(new_cost).map(|(a, b)| a - b);
    let pct = delta
        .zip(old_cost)
        .filter(|(_, a)| *a > 0.)
        .map(|(d, a)| 100. * d / a);
    let mut history = previous
        .and_then(|p| p["history"].as_array())
        .cloned()
        .unwrap_or_default();
    if let Some(changes) = new["transitions"].as_array() {
        history.extend(changes.iter().cloned());
    }
    let attempts = new["attempts"].clone();
    let coarse = new["coarse_s"].clone();
    let fine = new["fine_s"].clone();
    let (mut plan, decision, reason) = match old {
        Err(reason) => (new, "forced", reason),
        Ok(mut fixed) => match (old_cost, new_cost) {
            (Some(a), Some(b)) if b <= a * 0.95 && a - b >= 300. => {
                (new, "switched", "改善同时达到5%和300格".into())
            }
            (Some(_), Some(_)) => (
                fixed,
                "kept",
                "改善未同时达到5%和300格，原址刷新供料".into(),
            ),
            _ => {
                let warning = format!(
                    "重解失败或降级到{}，保留可行旧址。{} {}",
                    new["level"], new["failure"], new["transitions"]
                );
                eprintln!("{warning}");
                fixed["warning"] = json!(warning);
                (fixed, "kept", warning)
            }
        },
    };
    history.push(json!({"trigger":id,"reason":reason,"decision":decision,
        "old_cost":old_cost,"new_cost":new_cost,"delta":delta,"pct":pct,
        "level":plan["level"],"sites":plan["sites"],"cost":plan["cost"],"rates":plan["rates"],
        "rank":plan["rank"],"attempts":attempts,"coarse_s":coarse,"fine_s":fine,
        "pipe_estimate":plan["pipe_estimate"]}));
    plan["history"] = Json::Array(history);
    let at = if plan["level"] == 3 {
        None
    } else {
        Some(serde_json::from_value(plan["sites"][id]["origin"].clone())?)
    };
    Ok((at, Some(plan)))
}

pub(super) fn origin(
    ctx: &LogisticsContext,
    store: &WorldStore,
    surface: &str,
    id: &str,
) -> Result<Option<Tile>> {
    let (main, remaining, previous, mut obstacles, packs, built) = store.with_snapshot(Some(surface), |s| {
        let main = s.spatial.districts.get("bus-main").map(|d| {
            let (x, y) = d.bounds.center();
            (x.round() as i64, y.round() as i64)
        });
        let built: Vec<_> = IDS
            .into_iter()
            .filter(|&key| s.spatial.districts.contains_key(key))
            .collect();
        let remaining: Vec<_> = peers(id).iter().copied().filter(|key| !built.contains(key)).collect();
        let packs = s.spatial.districts.get(ORBIT).map(|d| (d.bounds.x0 + 12, d.bounds.y0 + 36));
        (
            main,
            remaining,
            s.district_data.get(reserve::PLAN).cloned(),
            reserve::fixed_obstacles(s, id),
            packs,
            built,
        )
    })?;
    let Some(main) = main else { return Ok(None) };
    if remaining.is_empty() || !remaining.contains(&id) {
        return Ok(None);
    }
    let waiting = |group: &[&'static str]| -> BTreeMap<&'static str, Site> {
        let sites = previous.as_ref().map(|p| &p["sites"]);
        group
            .iter()
            .filter(|&&key| !built.contains(&key))
            .filter_map(|&key| Some((key, serde_json::from_value(sites?[key].clone()).ok()?)))
            .collect()
    };
    let core_waiting = if LATE.contains(&id) { waiting(&CORE) } else { BTreeMap::new() };
    obstacles.extend(core_waiting.values().map(|s| s.area));
    let started = std::time::Instant::now();
    let t = std::time::Instant::now();
    let mut survey = Survey::scan(ctx, main)?;
    survey.sources.packs = packs;
    let roots = super::power::ready_poles_near(ctx, main, 2048.)?;
    let data = ctx.data();
    ctx.with_snap(|s| {
        let src = &mut survey.sources;
        src.account_for_existing(&s.district_data);
        for (k, b) in &src.bounds {
            if k.0 == "coal" {
                let rate = crate::logistics::ore::power_claims(s, *b, &data);
                if let Some(n) = src.amounts.get_mut(k) {
                    *n = n.saturating_sub(cost::reserve_for(rate));
                }
            }
        }
    });
    let radius = cost::radius(
        ctx.capability_profile(None, None)
            .requires_walkable_corridor,
        ctx.perception.enemies_disabled(surface),
        std::env::var("FAI_NAUVIS_DISTRICT_RADIUS")
            .ok()
            .and_then(|s| s.parse().ok()),
    );
    let survey_s = t.elapsed().as_secs_f64();
    let t = std::time::Instant::now();
    survey.price_distances(roots, radius)?;
    let distance_table_s = t.elapsed().as_secs_f64();
    let t = std::time::Instant::now();
    let mut rates = BTreeMap::new();
    let old = match prepare_rates(ctx, &remaining, &mut survey) {
        Ok(r) => {
            rates = r;
            reprice(
                previous.as_ref(),
                main,
                &remaining,
                &obstacles,
                &survey,
                &rates,
            )
        }
        Err(e) if e.is_command() || e.is_named("SolverError") || matches!(e, Error::Value(_)) => {
            Err(e.to_string())
        }
        Err(e) => return Err(e),
    };
    let (at, update) = select_or_replan(previous.as_ref(), id, old, || {
        with_fallback(id, &remaining, |ids| {
            if rates.len() != ids.len() {
                let partial = prepare_rates(ctx, ids, &mut survey)?;
                return pick_sites(main, ids, &obstacles, &survey, &partial, &BTreeMap::new());
            }
            pick_sites(main, ids, &obstacles, &survey, &rates, &BTreeMap::new())
        })
    })?;
    if let Some(mut plan) = update {
        for (key, site) in core_waiting {
            plan["sites"][key] = json!(site);
        }
        plan["radius"] = json!(radius);
        let n = plan["history"].as_array().unwrap().len() - 1;
        for (field, time) in [
            ("survey_s", survey_s),
            ("distance_table_s", distance_table_s),
            ("search_s", t.elapsed().as_secs_f64()),
            ("elapsed_s", started.elapsed().as_secs_f64()),
        ] {
            plan[field] = json!(time);
            plan["history"][n][field] = json!(time);
        }
        if CORE.contains(&id) && (id == ORBIT || !waiting(&LATE).is_empty()) {
            let late: Vec<_> = LATE.into_iter().filter(|key| !built.contains(key)).collect();
            hold_late(ctx, id, main, &late, &obstacles, &mut survey, &mut plan)?;
        }
        let mut tx = WorldTransaction::new(format!("plan_districts:{id}"));
        tx.expected_district_data
            .insert(reserve::PLAN.into(), previous);
        tx.district_data_updates.insert(reserve::PLAN.into(), plan);
        store.commit_tx(&tx, Some(surface))?;
    }
    Ok(at)
}

// Give the late districts the best ground the settled core sites leave over.
// Failing to find any only means they are placed when they are built.
fn hold_late(
    ctx: &LogisticsContext,
    id: &str,
    main: Tile,
    late: &[&'static str],
    obstacles: &[BoxI],
    survey: &mut Survey,
    plan: &mut Json,
) -> Result<()> {
    let clock = std::time::Instant::now();
    let core: BTreeMap<&str, Site> = CORE
        .into_iter()
        .filter_map(|key| Some((key, serde_json::from_value(plan["sites"][key].clone()).ok()?)))
        .collect();
    if late.is_empty() || plan["level"] == 3 {
        return Ok(());
    }
    if let Some(orbit) = core.get(ORBIT) {
        survey.sources.packs = Some(orbit.origin);
    }
    let ids: Vec<&str> = core.keys().copied().chain(late.iter().copied()).collect();
    let found = prepare_rates(ctx, late, survey)
        .and_then(|rates| pick_sites(main, &ids, obstacles, survey, &rates, &core));
    let mut entry = json!({"trigger":id,"decision":"held","elapsed_s":clock.elapsed().as_secs_f64()});
    match found {
        Ok(found) => {
            for key in late {
                plan["sites"][key] = found["sites"][key].clone();
                entry["sites"][key] = found["sites"][key].clone();
            }
            entry["rank"] = found["rank"].clone();
            entry["pipe_estimate"] = found["pipe_estimate"].clone();
        }
        Err(e) if e.is_command() || e.is_named("SolverError") || matches!(e, Error::Value(_)) => {
            crate::core::taskctl::checkpoint()?;
            crate::log_warn!("fai.placement", "后期工业区暂时没有合适的预留地：{e}");
            entry["decision"] = json!("not_held");
            entry["failure"] = json!(e.to_string());
        }
        Err(e) => return Err(e),
    }
    plan["history"].as_array_mut().unwrap().push(entry);
    Ok(())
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
        let (at, plan) = select_or_replan(None, MILITARY, Err("首次规划".into()), || {
            with_fallback(MILITARY, &[ORBIT, MILITARY], |ids| {
                if ids.len() > 1 {
                    return Err(Error::Command("待建区互相重叠".into()));
                }
                assert_eq!(ids, [MILITARY]);
                Ok(json!({"sites":{(MILITARY):current}}))
            })
        })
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
            Err("首次规划".into()),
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
        let p = pick_sites((87, -77), &[ORBIT, MILITARY], &[], &survey, &rates, &BTreeMap::new()).unwrap();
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
            row[12..225].fill(b'.');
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
        candidates(BLUE, &survey, &[], (0, 0), &Rates::new(), 213).unwrap()
    }

    #[test]
    fn long_module_cliff_excludes_site() {
        let mut g = extension_grid();
        let row = 42 * g.w;
        g.cells[row + 225..row + 299].fill(b'X');
        assert!(blue_candidates(g).is_empty());
    }

    #[test]
    fn off_slot_water_and_short_detours_are_allowed() {
        let mut g = extension_grid();
        let row = 60 * g.w;
        g.cells[row + 225..row + 325].fill(b'~');
        g.cells[42 * g.w + 241] = b'~';
        assert_eq!(blue_candidates(g.clone()).len(), 1);
        let row = 35 * g.w;
        g.cells[row + 225..row + 229].fill(b'~');
        assert_eq!(blue_candidates(g.clone()).len(), 1);
        g.cells[row + 229] = b'~';
        assert!(blue_candidates(g).is_empty());
    }

    #[test]
    fn reuse_projects_the_same_modules() {
        let mut g = extension_grid();
        let place = blue_candidates(g.clone()).pop().unwrap();
        let row = 60 * g.w;
        g.cells[row + 225..row + 325].fill(b'~');
        assert!(invalid(BLUE, &place, &[], |_| Ok(g.clone()))
            .unwrap()
            .is_none());
        let row = 51 * g.w;
        g.cells[row + 225..row + 299].fill(b'X');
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
        let wide = candidates(ORBIT, &survey, &[], main, &r, 640).unwrap();
        assert_eq!(
            wide.iter()
                .map(|s| s.origin)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            2
        );
        let rates = BTreeMap::from([(ORBIT, r)]);
        let plan = pick_sites(main, &[ORBIT], &[], &survey, &rates, &BTreeMap::new()).unwrap();
        assert_eq!(plan["rank"], 3);
        assert_eq!(plan["sites"][ORBIT]["distances"][CRUDE], 232);
        assert_eq!(plan["attempts"].as_array().unwrap().len(), 5);
        survey.sources.fields = oil_fields(&[(800, 184, 5_400_000.)]);
        let far = pick_sites(main, &[ORBIT], &[], &survey, &rates, &BTreeMap::new()).unwrap();
        assert!(far["orbit_oil_limit"].is_null());
    }

    #[test]
    fn equal_cost_prefers_wider_strip() {
        let mut grid = Grid::new(0, -8, 640, 96);
        grid.cells.fill(b'.');
        let survey = Survey {
            plain: Plain::new(&grid),
            grid,
            existing: vec![],
            sources: Sources::from([("iron-ore".into(), vec![(320, 36)])]),
        };
        let rates = BTreeMap::from([(ORBIT, Rates::from([("iron-ore".into(), 1.)]))]);
        let p = pick_sites((150, 36), &[ORBIT], &[], &survey, &rates, &BTreeMap::new()).unwrap();
        assert_eq!(p["rank"], 1);
        assert_eq!(p["cost"], 0.);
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
        assert_eq!(only[1].detour_cost, 278.);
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
                &Sources::from([("iron-ore".into(), vec![(-250, -150)])]),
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
        let mut priced = plan.clone();
        priced["level"] = json!(1);
        priced["cost"] = json!(picks.iter().map(|s| s.cost).sum::<f64>());
        let (at, update) =
            select_or_replan(Some(&plan), MILITARY, Ok(priced.clone()), || Ok(priced)).unwrap();
        assert_eq!(at, Some(picks[0].origin));
        assert_eq!(update.unwrap()["history"][0]["decision"], "kept");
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
        let scan = |b: BoxI| {
            let mut grid = Grid::new(b.x0, b.y0, b.x1, b.y1);
            grid.cells.fill(b'.');
            Ok(grid)
        };
        assert!(invalid(MILITARY, &planned, &[belt], scan)
            .unwrap()
            .is_none());
        let why = invalid(
            MILITARY,
            &planned,
            &[BoxI::new(328, -511, 370, -510)],
            |_| panic!("inside lease"),
        )
        .unwrap()
        .unwrap();
        let (_, update) =
            select_or_replan(Some(&plan), MILITARY, Err(why), || Ok(plan.clone())).unwrap();
        let updated = update.unwrap();
        assert!(updated["history"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("328"));
        assert_eq!(updated["history"][0]["decision"], "forced");
    }

    #[test]
    fn occupied_site_replans_only_remaining_districts_and_records_why() {
        let (near, far, _, _) = fixture();
        let plan = json!({"sites":{(ORBIT):near},"history":[{"reason":"初始"}]});
        let occupied = BoxI::new(350, -260, 354, -255);
        let (at, update) = select_or_replan(
            Some(&plan),
            ORBIT,
            Err(
                invalid(ORBIT, &near, &[occupied], |_| panic!("known obstruction"))
                    .unwrap()
                    .unwrap(),
            ),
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
    fn unrelated_bus_never_attempts_planning() {
        for id in ["bus-main", "bus-late-science", "bus-unknown"] {
            let (at, update) =
                select_or_replan(None, id, Err(String::new()), || panic!("solve")).unwrap();
            assert!(at.is_none() && update.is_none());
        }
    }

    #[test]
    fn rolling_compares_only_repriced_remaining_sites_and_preserves_history() {
        let previous = json!({"cost":999999.,"history":[{"sites":{(BLUE):{"oil":{"field":[0,1]},"feeds":{"coal":{"source":[5,4]}}}}}]});
        for (a, b, decision) in [
            (10000., 9510., "kept"),
            (5000., 4701., "kept"),
            (10000., 9600., "kept"),
            (6800., 6450., "switched"),
            (6000., 5700., "switched"),
        ] {
            let old = json!({"level":1,"cost":a,"sites":{(ORBIT):{"origin":[2,3]}}});
            let new = json!({"level":1,"cost":b,"sites":{(ORBIT):{"origin":[5,6]}}});
            let (at, plan) = select_or_replan(Some(&previous), ORBIT, Ok(old), || Ok(new)).unwrap();
            assert_eq!(at, Some(if decision == "kept" { (2, 3) } else { (5, 6) }));
            let p = plan.unwrap();
            assert_eq!(p["history"][0], previous["history"][0]);
            let h = &p["history"][1];
            assert_eq!(h["decision"], decision);
            assert_eq!(h["old_cost"], a);
            assert_eq!(h["new_cost"], b);
            assert_eq!(h["delta"], a - b);
            assert_eq!(h["pct"], 100. * (a - b) / a);
        }
        for failed in [true, false] {
            let old = json!({"level":1,"cost":4000.,"sites":{(ORBIT):{"origin":[2,3]}}});
            let (at, p) = select_or_replan(Some(&previous), ORBIT, Ok(old), || {
                if failed {
                    Err(Error::Command("重解失败".into()))
                } else {
                    Ok(json!({"level":3,"sites":{}}))
                }
            })
            .unwrap();
            assert_eq!(at, Some((2, 3)));
            let p = p.unwrap();
            assert_eq!(p["history"][1]["decision"], "kept");
            assert!(p["warning"].is_string());
        }
    }

    #[test]
    fn covered_copper_does_not_eliminate_the_blue_district() {
        let mut grid = Grid::new(-340, -200, 420, 200);
        grid.cells.fill(b'.');
        let main = BoxI::new(-33, -125, 207, -29);
        let mut survey = Survey {
            existing: vec![main],
            plain: Plain::new(&grid),
            grid,
            sources: Sources::default(),
        };
        let mut ports = cost::Ports::new();
        let item = "copper-ore";
        for member in ["s1:in_a", "s7:in_a", "s18:in"] {
            cost::add_ports(&mut ports, BLUE, item, 0.5, false, member);
        }
        let src = &mut survey.sources;
        src.ports.insert(BLUE.into(), ports);
        let points = vec![(36, -36), (-270, -78)];
        src.points.insert(item.into(), points.clone());
        for p in points {
            src.amounts.insert((item.into(), p), 1000000);
        }
        survey.price_distances(vec![(0, 0)], None).unwrap();
        let s = priced(
            BLUE,
            (-246, 91),
            160,
            &Rates::from([(item.into(), 1.5)]),
            &survey.sources,
            None,
        )
        .unwrap();
        assert!(!s.source_inside(main));
        assert_eq!(s.feeds["copper-ore#2"].source, (-270, -78));
    }

    #[test]
    fn p9_coal_corridor_forces_military_replanning() {
        let main = (87, -77);
        let original = site(MILITARY, (155, -651), 160, main, &Rates::new(), &Sources::default());
        let corridor = BoxI::new(341, -631, 373, -630);
        assert!(original.area.overlaps(&corridor));
        let previous = json!({"level":1,"sites":{(MILITARY):original}});
        let grid = Grid::new(100, -800, 900, -500);
        let survey = Survey {
            existing: vec![corridor],
            plain: Plain::new(&grid),
            grid,
            sources: Sources::default(),
        };
        let old = reprice(
            Some(&previous), main, &[MILITARY], &[corridor], &survey, &BTreeMap::new()
        );
        let replacement = json!({"level":1,"cost":999999.,"sites":{(MILITARY):{"origin":[164,-698]}}});
        let (at, p) = select_or_replan(Some(&previous), MILITARY, old, || Ok(replacement)).unwrap();
        assert_eq!(at, Some((164, -698)));
        let p = p.unwrap();
        let entry = &p["history"][0];
        assert_eq!(entry["decision"], "forced");
        assert!(entry["reason"].as_str().unwrap().contains("预留地有新增占用"));
        assert!(entry["old_cost"].is_null());
    }

    #[test]
    fn rolling_reprices_old_origin_with_new_power_and_stock_before_forcing() {
        let origin = (0, 0);
        let mut grid = Grid::new(-500, -100, 840, 110);
        grid.cells.fill(b'.');
        let mut survey = Survey {
            existing: vec![],
            plain: Plain::new(&grid),
            grid,
            sources: Sources::default(),
        };
        let mut ports = cost::Ports::new();
        cost::add_ports(&mut ports, MILITARY, "coal", 1., false, "s22-raw:in");
        let rates = BTreeMap::from([(MILITARY, Rates::from([("coal".into(), 1.)]))]);
        survey.sources.ports.insert(MILITARY.into(), ports);
        let old = site(
            MILITARY,
            origin,
            160,
            origin,
            &Rates::new(),
            &Sources::default(),
        );
        let previous = json!({"cost":999999.,"sites":{(MILITARY):old}});
        let new = json!({"level":1,"cost":1000000.,"sites":{(MILITARY):{"origin":[80,90]}}});
        for (root, amount, why) in [
            ((-396, 3), 180000, ""),
            ((-397, 3), 180000, "400"),
            ((-396, 3), 179999, "50"),
        ] {
            let src = &mut survey.sources;
            src.points.insert("coal".into(), vec![(180, 72), (320, 90)]);
            src.amounts.insert(("coal".into(), (180, 72)), 179999);
            src.amounts.insert(("coal".into(), (320, 90)), amount);
            src.book = Some(cost::Book::new(&survey.grid, src, vec![root], None).unwrap());
            let old = reprice(Some(&previous), origin, &[MILITARY], &[], &survey, &rates);
            let (_, p) =
                select_or_replan(Some(&previous), MILITARY, old, || Ok(new.clone())).unwrap();
            let plan = p.unwrap();
            let h = &plan["history"][0];
            if why.is_empty() {
                assert_eq!(h["decision"], "kept", "{h}");
                assert!(h["old_cost"].as_f64().unwrap() < 1000.);
                assert_eq!(
                    h["sites"][MILITARY]["feeds"]["coal#0"]["source"],
                    json!([320, 90])
                );
            } else {
                assert_eq!(h["decision"], "forced", "{h}");
                assert!(h["reason"].as_str().unwrap().contains(why), "{h}");
                assert_eq!(h["sites"][MILITARY]["origin"], json!([80, 90]));
            }
        }
    }

    #[test]
    fn per_root_iron_and_new_coal_use_the_near_field_without_overspending() {
        for (id, item, start, near, far, loads, stock) in [
            (
                MILITARY,
                "iron-ore",
                (33, -697),
                (154, -617),
                (303, -617),
                vec![0.625, 1.25, 1.25],
                441915,
            ),
            (
                ORBIT,
                "coal",
                (-930, -45),
                (-792, 4),
                (-400, 4),
                vec![0.675, 0.635],
                140000,
            ),
        ] {
            let mut grid = Grid::new(start.0 - 30, start.1 - 100, start.0 + 800, start.1 + 180);
            grid.cells.fill(b'.');
            let mut src = Sources::default();
            let mut ports = cost::Ports::new();
            for (i, &load) in loads.iter().enumerate() {
                cost::add_ports(
                    &mut ports,
                    id,
                    item,
                    load,
                    id == ORBIT && i > 0,
                    &format!("s{i}:in"),
                );
            }
            src.ports.insert(id.into(), ports);
            let rates = Rates::from([(item.into(), loads.iter().sum())]);
            for visible in [false, true] {
                src.points.insert(
                    item.into(),
                    if visible { vec![far, near] } else { vec![far] },
                );
                src.amounts.insert((item.into(), near), stock);
                src.amounts.insert((item.into(), far), 800000);
                src.book = Some(cost::Book::new(&grid, &src, vec![start], None).unwrap());
                let s = priced(id, start, 160, &rates, &src, None).unwrap();
                assert_eq!(
                    s.feeds[&format!("{item}#0")].source,
                    if visible { near } else { far }
                );
                let used = s
                    .feeds
                    .values()
                    .filter(|f| f.source == near)
                    .map(|f| f.rate)
                    .sum();
                assert!(cost::reserve_for(used) <= stock);
                assert!(s.feeds.values().any(|f| f.source == far));
            }
        }
    }

    #[test]
    fn power_relays_only_use_previously_connected_sites() {
        let (mut a, mut b, _, _) = fixture();
        a.anchors = vec![(0, 0)];
        b.anchors = vec![(320, 240)];
        b.direct = false;
        assert!(choose(&[vec![b.clone()], vec![a.clone()]]).is_none());
        assert!(choose(&[vec![a.clone()], vec![b.clone()]]).is_some());
        b.anchors[0].1 += 1;
        assert!(choose(&[vec![a], vec![b]]).is_none());
    }

    #[test]
    fn shared_ore_is_reserved_for_fifty_hours_and_reassigned() {
        let mk = |x| cost::Choice {
            source: (x, -1000),
            cluster_box: Some(BoxI::new(x, -1000, x + 8, -992)),
            amount: Some(360_000),
            length: x as u32,
            fill: 0,
            lines: 1,
            platform_lines: 0,
        };
        let mut a = site(
            BLUE,
            (0, 0),
            300,
            (0, 0),
            &Rates::from([("coal".into(), 1.)]),
            &Sources::from([("coal".into(), vec![(42, -1000)])]),
        );
        let mut b = a.clone();
        let f = b.feeds.get_mut("coal").unwrap();
        f.quote = Some(mk(42));
        f.alternatives = vec![mk(132)];
        assert!(b.allocate(&[a.clone()]));
        assert_eq!(b.feeds["coal"].source, (42, -1000));
        a.feeds.get_mut("coal").unwrap().rate = 1.001;
        let price = b.cost;
        assert!(b.allocate(&[a]));
        assert_eq!(b.feeds["coal"].source, (132, -1000));
        assert_eq!(b.feeds["coal"].cluster_box, mk(132).cluster_box);
        assert_eq!(b.cost - price, 90.);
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
        let (orbit, ports) = forecast(ORBIT, &data, &tech).unwrap();
        assert_eq!(ports[CRUDE].len(), 4);
        assert_eq!(ports["coal"][0].member, "s12-raw:in");
        assert_eq!(ports["coal"].last().unwrap().member, "s11-raw:in");
        assert_eq!(
            forecast(MILITARY, &data, &tech).unwrap().1["iron-ore"][0].member,
            "s3-iron-plate:in_a"
        );
        assert_eq!(ports["water"].len(), 13);
        assert_eq!(ports["water"].iter().filter(|p| p.platform).count(), 5);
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

    #[test]
    fn late_forecast_matches_the_built_purple_and_yellow_ledgers() {
        let data = crate::rules::gamedata::bundled_space_age();
        let tech = TechState::from_export(&json!({}), &json!({}));
        for (id, roots, taps) in [
            (
                SCIENCE,
                [("iron-ore", 26.25), ("copper-ore", 10.), ("coal", 1.67), ("stone", 6.25), (CRUDE, 34.18), ("water", 45.3)],
                [2, 1, 1, 2, 2, 5],
            ),
            (
                UTILITY,
                [("iron-ore", 16.88), ("copper-ore", 25.), ("coal", 1.92), ("stone", 0.), (CRUDE, 0.), ("water", 0.)],
                [2, 2, 1, 0, 3, 9],
            ),
        ] {
            let (rates, ports) = forecast(id, &data, &tech).unwrap();
            println!("forecast {id} {rates:?}");
            for ((item, rate), n) in roots.into_iter().zip(taps) {
                assert_eq!(ports.get(item).map_or(0, Vec::len), n, "{id} {item}");
                assert!(rate == 0. || (rates[item] - rate).abs() < 0.05, "{id} {item} {}", rates[item]);
            }
            assert!(ports[CRUDE][1..].iter().chain(&ports["water"][1..]).all(|p| p.join_previous));
        }
    }

    // Two equal strips for the purple district, one on each side of the ore.
    fn late_survey(packs: Tile) -> Survey {
        let mut grid = Grid::new(-1100, -400, 1100, 400);
        grid.cells.fill(b'B');
        for x0 in [-1000i64, 0] {
            for y in -36i64..60 {
                let i = (y - grid.y0) as usize * grid.w + (x0 - grid.x0) as usize;
                grid.cells[i..i + 700].fill(b'.');
            }
        }
        Survey {
            existing: vec![],
            plain: Plain::new(&grid),
            grid,
            sources: Sources {
                packs: Some(packs),
                ..Sources::from([("stone".into(), vec![(-150, -80)])])
            },
        }
    }

    #[test]
    fn late_site_pays_for_its_science_belt_to_the_orbital_bus() {
        let rates = BTreeMap::from([(SCIENCE, Rates::from([("stone".into(), 1.)]))]);
        let pick = |packs| {
            let p = pick_sites((0, 0), &[SCIENCE], &[], &late_survey(packs), &rates, &BTreeMap::new()).unwrap();
            serde_json::from_value::<Site>(p["sites"][SCIENCE].clone()).unwrap()
        };
        let (west, east) = (pick((-1000, 200)), pick((1000, 200)));
        assert!(west.origin.0 < -600 && east.origin.0 >= 0, "{:?} {:?}", west.origin, east.origin);
        assert_eq!(west.pack_belt, distance((west.origin.0 + pack_exit(SCIENCE), west.origin.1), (-1000, 200)));
    }

    #[test]
    fn late_sites_leave_the_settled_orbital_site_alone() {
        let survey = late_survey((-1000, 0));
        let orbit = site(ORBIT, (-980, 0), 300, (0, 0), &Rates::new(), &Sources::default());
        let held = BTreeMap::from([(ORBIT, orbit.clone())]);
        let rates = BTreeMap::from([(SCIENCE, Rates::from([("stone".into(), 1.)]))]);
        let p = pick_sites((0, 0), &[ORBIT, SCIENCE], &[], &survey, &rates, &held).unwrap();
        let late: Site = serde_json::from_value(p["sites"][SCIENCE].clone()).unwrap();
        assert_eq!(p["sites"][ORBIT]["origin"], json!(orbit.origin));
        assert!(!late.area.overlaps(&orbit.area) && late.origin.0 >= 0);
    }

    #[test]
    fn late_districts_never_join_the_core_solve() {
        for id in CORE {
            assert_eq!(peers(id), CORE);
        }
        for id in LATE {
            assert_eq!(peers(id), LATE);
        }
        assert_eq!([CORE.as_slice(), LATE.as_slice()].concat(), IDS);
    }

    #[test]
    fn late_site_rejects_a_cliff_that_would_push_modules_past_the_detour_limit() {
        let mut grid = Grid::new(-12, -36, 900, 60);
        grid.cells.fill(b'.');
        let clear = Plain::new(&grid);
        assert!(Expansion::new(UTILITY).fits(&clear, 12, 36));
        for row in grid.cells.chunks_exact_mut(grid.w) {
            row[350..430].fill(b'X');
        }
        assert!(!Expansion::new(UTILITY).fits(&Plain::new(&grid), 12, 36));
    }
}
