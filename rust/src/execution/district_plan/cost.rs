use super::{
    distance::{Kind, Terrain, INF},
    *,
};
use crate::logistics::base::dist_f;
pub(super) const GAP: f64 = 400.;
const HOURS: f64 = 50.;
const FILL: u32 = 8;
pub(super) fn reserve_for(rate: f64) -> u64 {
    (rate * HOURS * 3600. - 1e-6).ceil() as u64
}

// Relative inlet positions from completed first batches, like P6/P10/P11.
// Use the forecast's count (including both legs of a mixed ore/fuel line).
// A new recipe with extra ports reuses the nearest known module group.
fn offsets(id: &str, item: &str, platform: bool) -> &'static [Tile] {
    match (id, item, platform) {
        (BLUE, "iron-ore", _) => &[(14, 10), (78, 14), (209, 16)],
        (BLUE, "copper-ore", _) => &[(4, 10), (51, 10), (175, 14)],
        (BLUE, "coal", _) => &[
            (4, 10),
            (14, 10),
            (51, 10),
            (78, 14),
            (175, 14),
            (209, 16),
            (258, 10),
        ],
        (BLUE, CRUDE, _) => &[(163, 13)],
        (BLUE, "water", _) => &[(324, 9)],
        (MILITARY, "iron-ore", _) => &[(15, 11), (86, 15), (190, 15)],
        (MILITARY, "copper-ore", _) => &[(4, 11), (57, 11), (173, 11)],
        (MILITARY, "coal", _) => &[(213, 10)],
        (MILITARY, "stone", _) => &[(270, 15)],
        (ORBIT, "iron-ore", false) => &[(84, 27)],
        (ORBIT, "copper-ore", false) => &[(40, 36)],
        (ORBIT, "coal", false) => &[(138, 10)],
        (ORBIT, CRUDE, false) => &[(7, 13), (17, 13), (27, 13)],
        (ORBIT, "water", false) => &[
            (5, 13),
            (15, 13),
            (25, 13),
            (70, 5),
            (114, 6),
            (126, 6),
            (272, 9),
            (285, 9),
        ],
        (ORBIT, "iron-ore", true) => &[(426, 24)],
        (ORBIT, "copper-ore", true) => &[(379, 16)],
        (ORBIT, "coal", true) => &[(379, 16), (426, 24), (496, 10)],
        (ORBIT, CRUDE, true) => &[(366, 13)],
        (ORBIT, "water", true) => &[(364, 13), (409, 6), (468, 5), (595, 9), (609, 9)],
        _ => &[(150, 10)],
    }
}
#[derive(Clone, Copy)]
pub(super) struct Port {
    pub at: Tile,
    pub platform: bool,
}
pub(super) type Ports = BTreeMap<String, Vec<Port>>;
pub(super) fn add_ports(ports: &mut Ports, id: &str, item: &str, rate: f64, platform: bool) {
    if rate <= 0. {
        return;
    }
    let group = ports.entry(item.into()).or_default();
    let pattern = offsets(id, item, platform);
    let seq = group.iter().filter(|p| p.platform == platform).count();
    let at = pattern[seq.min(pattern.len() - 1)];
    let throughput = if matches!(item, CRUDE | "water") {
        1200.
    } else {
        15.
    };
    group.extend(std::iter::repeat_n(
        Port { at, platform },
        (rate / throughput).ceil() as usize,
    ));
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Choice {
    pub source: Tile,
    pub length: u32,
    pub fill: u32,
    pub amount: Option<u64>,
    pub lines: u32,
    pub platform_lines: u32,
}
impl Choice {
    pub fn price(&self) -> f64 {
        (self.length + FILL * self.fill) as f64
    }
    pub fn fits(&self, used: f64) -> bool {
        self.amount.is_none_or(|amount| amount >= reserve_for(used))
    }
}

struct Map {
    source: Tile,
    amount: Option<u64>,
    d: Vec<u16>,
    oil: Option<usize>,
}
pub(super) struct Book {
    terrain: Terrain,
    maps: BTreeMap<String, Vec<Map>>,
    wire: Vec<u16>,
    roots: Vec<Tile>,
    pub radius: Option<f64>,
}

fn shifted(a: Tile, b: Tile) -> Tile {
    (a.0 + b.0, a.1 + b.1)
}
// A subset of actual first-batch small poles, excluding mine spurs and later
// platform construction. Use their centres for the same gap test as power.rs.
fn poles(id: &str) -> &'static [Tile] {
    match id {
        BLUE => &[
            (4, 3),
            (5, 8),
            (38, 12),
            (82, 8),
            (131, 3),
            (174, 8),
            (213, 8),
            (259, 3),
            (301, 8),
            (341, 3),
            (352, 11),
            (359, 3),
        ],
        MILITARY => &[
            (4, 3),
            (5, 8),
            (47, 3),
            (89, 3),
            (133, 3),
            (175, 3),
            (221, 7),
            (258, 3),
            (302, 7),
            (327, 8),
            (330, 3),
        ],
        _ => &[
            (4, 3),
            (9, 8),
            (39, 26),
            (57, 12),
            (83, 20),
            (101, 18),
            (149, 12),
            (188, 3),
            (230, 3),
            (266, 7),
            (307, 3),
            (351, 3),
            (356, 9),
        ],
    }
}
fn near(a: Tile, b: Tile) -> bool {
    (a.0 - b.0).abs() <= GAP as i64
        && (a.1 - b.1).abs() <= GAP as i64
        && dist_f((a.0 as f64, a.1 as f64), (b.0 as f64, b.1 as f64)) <= GAP
}
pub(super) fn reaches(from: &[Tile], to: &[Tile]) -> bool {
    from.iter().any(|&a| to.iter().any(|&b| near(a, b)))
}
pub(super) fn radius(character: bool, no_enemies: bool, cap: Option<f64>) -> Option<f64> {
    (character || !no_enemies).then(|| cap.filter(|n| n.is_finite() && *n > 0.).unwrap_or(512.))
}
pub(super) fn in_radius(main: Tile, at: Tile, id: &str, r: Option<f64>) -> bool {
    r.is_none_or(|limit| {
        dist_f(
            (main.0 as f64, main.1 as f64),
            (
                (at.0 + reserve::width(id) / 2 - 6) as f64,
                (at.1 + 12) as f64,
            ),
        ) <= limit
    })
}
impl Book {
    pub fn new(grid: &Grid, s: &Sources, roots: Vec<Tile>, radius: Option<f64>) -> Result<Self> {
        let terrain = Terrain::new(grid);
        let mut maps = BTreeMap::new();
        for (item, points) in &s.points {
            let mut list = Vec::new();
            if item == "water" {
                list.push(Map {
                    source: (0, 0),
                    amount: None,
                    d: terrain.field(points, Kind::Pipe),
                    oil: None,
                });
            } else {
                for &source in points {
                    crate::core::taskctl::checkpoint()?;
                    let amount = s.amounts.get(&(item.clone(), source)).copied();
                    let mut tiles = vec![];
                    // The weighted centre can be between deposits or occupied.
                    // Seed a single field with the dry centre and rim of the cluster.
                    if let Some(b) = s.bounds.get(&(item.clone(), source)) {
                        for y in b.y0.max(grid.y0)..b.y1.min(grid.y1) {
                            for x in b.x0.max(grid.x0)..b.x1.min(grid.x1) {
                                if grid.at((x, y)) == b'R' {
                                    tiles.push((x, y))
                                }
                            }
                        }
                    }
                    if tiles.is_empty() {
                        tiles.push(source)
                    }
                    list.push(Map {
                        source,
                        amount,
                        d: terrain.field(&tiles, Kind::Belt),
                        oil: None,
                    });
                }
            }
            maps.insert(item.clone(), list);
        }
        let mut fields = vec![];
        for (i, f) in s.fields.iter().enumerate() {
            crate::core::taskctl::checkpoint()?;
            let taps = f
                .wells
                .iter()
                .flat_map(|&p| [(-2, -1), (1, -2), (2, 1), (-1, 2)].map(|t| shifted(p, t)))
                .collect::<Vec<_>>();
            fields.push(Map {
                source: f.wells[0],
                amount: None,
                d: terrain.field(&taps, Kind::Pipe),
                oil: Some(i),
            });
        }
        maps.insert(CRUDE.into(), fields);
        let wire = terrain.field(&roots, Kind::Wire);
        Ok(Self {
            terrain,
            maps,
            wire,
            roots,
            radius,
        })
    }
    pub fn connect(&self, id: &str, p: Tile) -> Option<(u16, Vec<Tile>)> {
        let anchors = poles(id)
            .iter()
            .map(|&q| shifted(p, q))
            .filter(|&t| self.terrain.port(t).1 == 0)
            .collect::<Vec<_>>();
        let d = anchors
            .iter()
            .map(|&t| self.wire[self.terrain.index(t)])
            .min()?;
        (d != INF).then_some((d, anchors))
    }
    pub fn direct(&self, s: &Site) -> bool {
        reaches(&s.anchors, &self.roots)
    }
    pub fn quote(
        &self,
        s: &Sources,
        at: Tile,
        item: &str,
        rate: f64,
        ports: &[Port],
        field: Option<Tile>,
    ) -> Vec<Choice> {
        let targets: Vec<_> = ports
            .iter()
            .map(|p| (self.terrain.port(shifted(at, p.at)), p.platform))
            .collect();
        let mut choices = vec![];
        for map in &self.maps[item] {
            if let Some(i) = map.oil {
                if s.fields[i].capacity + 1e-9 < rate * MARGIN
                    || field.is_some_and(|f| f != map.source)
                {
                    continue;
                }
            }
            let mut choice = Choice {
                source: map.source,
                amount: map.amount,
                length: 0,
                fill: 0,
                lines: ports.len() as u32,
                platform_lines: ports.iter().filter(|p| p.platform).count() as u32,
            };
            if !choice.fits(rate) {
                continue;
            }
            let mut ok = true;
            for &((i, fill), platform) in &targets {
                if map.d[i] == INF || fill == INF {
                    if !platform {
                        ok = false;
                        break;
                    }
                    // A platform projection can shift during expansion. Do not
                    // turn an unavailable future inlet into a hard rejection.
                    choice.length += self.terrain.span();
                    continue;
                }
                choice.length += map.d[i] as u32 + 1 + fill as u32;
                if platform {
                    choice.fill += fill as u32
                }
            }
            if ok {
                choices.push(choice)
            }
        }
        choices.sort_by_key(|c| c.length + FILL * c.fill);
        choices
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pole_distance_is_euclidean_and_inclusive() {
        assert!(reaches(&[(240, 320)], &[(0, 0)]));
        assert!(!reaches(&[(240, 321)], &[(0, 0)]));
    }
    #[test]
    fn radius_is_only_for_walking_or_enemies() {
        assert!(in_radius((0, 0), (600, 0), BLUE, radius(false, true, None)));
        assert!(!in_radius(
            (0, 0),
            (600, 0),
            BLUE,
            radius(false, false, None)
        ));
        assert!(!in_radius((0, 0), (600, 0), BLUE, radius(true, true, None)));
        assert!(in_radius(
            (0, 0),
            (600, 0),
            BLUE,
            radius(true, true, Some(1000.))
        ));
    }
}
