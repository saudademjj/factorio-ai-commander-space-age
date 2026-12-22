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

// Relative inlet positions from completed first batches, like P6/P10/P11,
// moved west by the room that direct modules save.
// Use the forecast's count (including both legs of a mixed ore/fuel line).
// A new recipe with extra ports reuses the nearest known module group.
fn offsets(id: &str, item: &str, platform: bool) -> &'static [Tile] {
    match (id, item, platform) {
        (BLUE, "iron-ore", _) => &[(14, 10), (51, 14), (141, 16)],
        (BLUE, "copper-ore", _) => &[(4, 10), (36, 10), (126, 14)],
        (BLUE, "coal", _) => &[
            (4, 10),
            (14, 10),
            (36, 10),
            (51, 14),
            (126, 14),
            (141, 16),
            (175, 10),
        ],
        (BLUE, CRUDE, _) => &[(114, 13)],
        (BLUE, "water", _) => &[(237, 9)],
        (MILITARY, "iron-ore", _) => &[(15, 11), (60, 15), (142, 15)],
        (MILITARY, "copper-ore", _) => &[(4, 11), (43, 11), (125, 11)],
        (MILITARY, "coal", _) => &[(165, 10)],
        (MILITARY, "stone", _) => &[(222, 15)],
        (ORBIT, "iron-ore", false) => &[(65, 27)],
        (ORBIT, "copper-ore", false) => &[(40, 36)],
        (ORBIT, "coal", false) => &[(117, 10)],
        (ORBIT, CRUDE, false) => &[(7, 13), (17, 13), (27, 13)],
        (ORBIT, "water", false) => &[
            (5, 13),
            (15, 13),
            (25, 13),
            (51, 5),
            (93, 6),
            (105, 6),
            (250, 9),
            (263, 9),
        ],
        (ORBIT, "iron-ore", true) => &[(385, 24)],
        (ORBIT, "copper-ore", true) => &[(357, 16)],
        (ORBIT, "coal", true) => &[(357, 16), (385, 24), (436, 10)],
        (ORBIT, CRUDE, true) => &[(344, 13)],
        (ORBIT, "water", true) => &[(342, 13), (387, 6), (420, 5), (531, 9), (538, 9)],
        (SCIENCE, "iron-ore", _) => &[(74, 45), (91, 45)],
        (SCIENCE, "copper-ore", _) => &[(30, 36)],
        (SCIENCE, "coal", _) => &[(156, 10)],
        (SCIENCE, "stone", _) => &[(256, 10), (287, 18)],
        (SCIENCE, CRUDE, _) => &[(7, 13), (17, 13)],
        (SCIENCE, "water", _) => &[(5, 13), (15, 13), (60, 5), (140, 5), (148, 5)],
        (UTILITY, "iron-ore", _) => &[(105, 33), (122, 33)],
        (UTILITY, "copper-ore", _) => &[(40, 42), (57, 42)],
        (UTILITY, "coal", _) => &[(196, 10)],
        (UTILITY, CRUDE, _) => &[(7, 13), (17, 13), (27, 13)],
        (UTILITY, "water", _) => &[
            (5, 13),
            (15, 13),
            (25, 13),
            (87, 6),
            (152, 5),
            (160, 5),
            (168, 5),
            (336, 9),
            (349, 9),
        ],
        _ => &[(150, 10)],
    }
}
#[derive(Clone, Debug)]
pub(super) struct Port {
    pub at: Tile,
    pub platform: bool,
    pub join_previous: bool,
    pub rate: f64,
    pub member: String,
}
pub(super) type Ports = BTreeMap<String, Vec<Port>>;
pub(super) fn add_ports(
    ports: &mut Ports,
    id: &str,
    item: &str,
    rate: f64,
    platform: bool,
    member: &str,
) {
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
    // The two paired construction ledgers agree on the supply roots:
    // blue fuel splits 4+3, platform fuel has its own belt, and the
    // platform branches from the orbital water and crude roots.
    let join_previous = match (id, item) {
        (BLUE, "coal") => matches!(seq,1..=3 | 5..=6),
        (ORBIT, "coal") => platform && seq > 0,
        (ORBIT | SCIENCE | UTILITY, CRUDE | "water") => !group.is_empty(),
        (SCIENCE, "stone") | (UTILITY, "iron-ore" | "copper-ore") => seq == 1,
        _ => false,
    };
    for line in 0..(rate / throughput).ceil() as usize {
        group.push(Port {
            at,
            platform,
            join_previous: (line == 0 && join_previous)
                || line > 0 && !matches!(item, CRUDE | "water"),
            rate: (rate - line as f64 * throughput).min(throughput),
            member: member.to_owned(),
        });
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Choice {
    pub source: Tile,
    #[serde(skip)]
    pub cluster_box: Option<BoxI>,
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

// Belts a solid root really gets: one per 15/s, and one per mine when the
// field is too short for a single two-row mine with all its drills.
fn belts(rate: f64, field: Option<BoxI>) -> u32 {
    let drills = (rate / 0.5 - 1e-6).ceil();
    let row = field.map_or(f64::INFINITY, |b| {
        (2 * ((b.x1 - b.x0).max(b.y1 - b.y0) / 3)).max(2) as f64
    });
    (rate / 15. - 1e-6).ceil().max((drills / row).ceil()).max(1.) as u32
}

// One terrain-priced trunk per root, plus the rectilinear bus run
// between adjacent taps. Landing connectors are charged once per port.
fn price_routes(
    choice: &mut Choice,
    ports: &[Port],
    targets: &[(usize, u16)],
    d: &[u16],
    span: u32,
    belts: u32,
) -> bool {
    let mut nearest: Option<u32> = Some(0);
    for (n, (p, &(i, fill))) in ports.iter().zip(targets).enumerate() {
        if p.join_previous {
            choice.length += distance(ports[n - 1].at, p.at) as u32;
        } else {
            choice.length += nearest.unwrap_or(span);
            nearest = None;
            choice.lines += 1;
            choice.platform_lines += u32::from(p.platform);
        }
        if fill == INF || d[i] == INF {
            if !p.platform {
                return false;
            }
            // A future entrance may shift. Keep a finite soft penalty,
            // including when another tap already reaches the shared root.
            if p.join_previous || ports.get(n + 1).is_some_and(|next| next.join_previous) {
                choice.length += span;
            }
            continue;
        }
        nearest = Some(nearest.unwrap_or(u32::MAX).min(u32::from(d[i]) + 1));
        choice.length += u32::from(fill);
        if p.platform {
            choice.fill += u32::from(fill)
        }
    }
    choice.length += nearest.unwrap_or(span) * belts;
    choice.lines += belts - 1;
    true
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
        SCIENCE => &[
            (4, 3),
            (9, 8),
            (36, 3),
            (73, 8),
            (116, 3),
            (143, 8),
            (167, 3),
            (185, 3),
            (216, 7),
            (257, 12),
            (290, 3),
            (319, 3),
        ],
        UTILITY => &[
            (4, 3),
            (26, 3),
            (43, 3),
            (62, 20),
            (94, 3),
            (110, 14),
            (135, 3),
            (162, 3),
            (190, 12),
            (214, 3),
            (245, 3),
            (282, 10),
            (298, 3),
            (346, 3),
            (384, 3),
            (422, 12),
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
            .map(|p| self.terrain.port(shifted(at, p.at)))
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
                cluster_box: s.bounds.get(&(item.to_owned(), map.source)).copied(),
                amount: map.amount,
                length: 0,
                fill: 0,
                lines: 0,
                platform_lines: 0,
            };
            if !choice.fits(rate) {
                continue;
            }
            let belts = if matches!(item, CRUDE | "water") { 1 } else { belts(rate, choice.cluster_box) };
            let ok = price_routes(&mut choice, ports, &targets, &map.d, self.terrain.span(), belts);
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
    fn estimate(id: &str, item: &str, main: usize, platform: usize, ds: &[u16]) -> Choice {
        let mut ports = Ports::new();
        for i in 0..main + platform {
            add_ports(&mut ports, id, item, 1., i >= main, "test");
        }
        let mut q = Choice {
            source: (0, 0),
            cluster_box: None,
            length: 0,
            fill: 0,
            amount: None,
            lines: 0,
            platform_lines: 0,
        };
        let targets = (0..ds.len()).map(|i| (i, 0)).collect::<Vec<_>>();
        assert!(price_routes(&mut q, &ports[item], &targets, ds, 2000, 1));
        q
    }
    #[test]
    fn material_roots_pay_for_one_trunk_each() {
        let coal = estimate(BLUE, "coal", 7, 0, &[200, 100, 250, 400, 70, 50, 100]);
        assert_eq!((coal.lines, coal.length), (2, 101 + 51 + 51 + 57));
        let iron = estimate(BLUE, "iron-ore", 3, 0, &[200, 100, 150]);
        assert_eq!((iron.lines, iron.length), (3, 453));
        let oil = estimate(ORBIT, CRUDE, 3, 1, &[500, 400, 300, 20]);
        assert_eq!((oil.lines, oil.length), (1, 21 + 337));
        let water = estimate(ORBIT, "water", 8, 5, &[30; 13]);
        assert_eq!(water.lines, 1);
        let fuel = estimate(ORBIT, "coal", 1, 3, &[10, 15, 20, 30]);
        assert_eq!((fuel.lines, fuel.platform_lines), (2, 1));
    }
    #[test]
    fn heavy_ore_roots_pay_for_every_parallel_belt() {
        let square = |n| Some(BoxI::new(0, 0, n, n));
        assert_eq!([belts(7.5, square(40)), belts(13.125, None)], [1, 1]);
        assert_eq!(belts(25., square(56)), 2);
        // 27 drills in two rows need 42 tiles.
        assert_eq!([belts(13.125, square(40)), belts(13.125, square(42))], [2, 1]);
        let mut ports = Ports::new();
        for _ in 0..2 {
            add_ports(&mut ports, UTILITY, "copper-ore", 12.5, false, "test");
        }
        let price = |n| {
            let mut q = Choice {
                source: (0, 0),
                cluster_box: None,
                length: 0,
                fill: 0,
                amount: None,
                lines: 0,
                platform_lines: 0,
            };
            assert!(price_routes(&mut q, &ports["copper-ore"], &[(0, 0), (1, 0)], &[300, 320], 2000, n));
            (q.lines, q.length)
        };
        assert_eq!([price(1), price(2)], [(1, 17 + 301), (2, 17 + 602)]);
    }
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
