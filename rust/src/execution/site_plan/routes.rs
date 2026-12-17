//! All estimates use rectilinear terminal trees, independent of corridor tiling.
use super::*;

pub(super) fn tree(points: &[Tile]) -> i64 {
    if points.is_empty() {
        return 0;
    }
    let mut best = vec![i64::MAX; points.len()];
    best[0] = 0;
    let mut total = 0;
    for _ in points {
        let (i, w) = best
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, n)| *n >= 0)
            .min_by_key(|(_, n)| *n)
            .unwrap();
        total += w;
        best[i] = -1;
        for (j, d) in best.iter_mut().enumerate() {
            *d = (*d).min(dist(points[i], points[j]));
        }
    }
    total
}

// One terminal per local drill bank, just as the allocator uses one per patch.
pub(super) fn banks(drills: Vec<Tile>) -> Vec<Tile> {
    clustered(drills, 10)
}
fn clustered(mut drills: Vec<Tile>, radius: i64) -> Vec<Tile> {
    let mut ends = vec![];
    while let Some(p) = drills.pop() {
        let mut bank = vec![p];
        let mut i = 0;
        while i < bank.len() {
            drills.retain(|&t| {
                if (t.0 - bank[i].0).abs() <= radius && (t.1 - bank[i].1).abs() <= radius {
                    bank.push(t);
                    false
                } else {
                    true
                }
            });
            i += 1;
        }
        ends.push(
            *bank
                .iter()
                .min_by_key(|&&t| bank.iter().map(|&u| dist(t, u)).sum::<i64>())
                .unwrap(),
        );
    }
    ends
}

#[derive(Clone, Copy)]
pub(super) struct Node {
    pub group: usize,
    pub offset: Tile,
    pub original: Tile,
}
impl Node {
    pub fn at(self, lots: &[Lot]) -> Tile {
        let l = lots[self.group];
        (l.at.0 + 12 + self.offset.0, l.at.1 + 36 + self.offset.1)
    }
}
pub(super) struct Link {
    pub source: Node,
    pub target: Node,
    pub item: String,
    pub rate: f64,
    pub from: String,
    pub to: String,
    pub inferred: bool,
}

pub(super) fn dependencies(ledger: &Json, nodes: &BTreeMap<String, Node>) -> Vec<Link> {
    let mut links = vec![];
    for district in ledger["district_data"].as_object().unwrap().values() {
        let bus = &district["bus_state"];
        let items: BTreeMap<_, _> = rows(&bus["lanes"])
            .iter()
            .map(|l| (number(&l["index"]), l["item"].as_str().unwrap_or_default()))
            .collect();
        for tap in rows(&bus["taps"]) {
            let to = tap["module"].as_str().unwrap_or_default();
            let Some(&target) = nodes.get(to) else {
                continue;
            };
            let lane = number(&tap["lane"]);
            let Some(&item) = items.get(&lane) else {
                continue;
            };
            let pid = |s: &str| s.split(':').next().unwrap().to_owned();
            let rate = tap["rate"].as_f64().unwrap_or(0.);
            if rate <= 0. {
                continue;
            }
            let src = rows(&bus["feeds"])
                .iter()
                .filter_map(|f| {
                    let from = f["module"].as_str()?;
                    let source = *nodes.get(from)?;
                    let other = number(&f["lane"]);
                    if items.get(&other) != Some(&item) {
                        return None;
                    }
                    Some((
                        (
                            other != lane,
                            pid(from) != pid(to),
                            dist(source.original, target.original),
                        ),
                        source,
                        from,
                    ))
                })
                .min_by_key(|v| v.0);
            if let Some(((inferred, _, _), source, from)) = src {
                links.push(Link {
                    source,
                    target,
                    item: item.to_owned(),
                    rate,
                    from: from.to_owned(),
                    to: to.to_owned(),
                    inferred,
                });
            }
        }
    }
    links
}

// Dedicated lane per item. Two lanes of up to 15/s per fast belt.
pub(super) fn belts(rates: &Rates) -> i64 {
    let lanes: i64 = rates.values().map(|r| (r / 15.).ceil() as i64).sum();
    (lanes + 1) / 2
}

pub(super) fn transfers(links: &[Link], lots: &[Lot]) -> (i64, f64, Vec<Json>) {
    let mut groups: BTreeMap<(usize, usize), (Rates, Vec<Tile>, Vec<Json>)> = BTreeMap::new();
    for l in links {
        let key = (l.source.group, l.target.group);
        if key.0 == key.1 {
            continue;
        }
        let (rates, points, detail) = groups.entry(key).or_default();
        *rates.entry(l.item.clone()).or_default() += l.rate;
        points.extend([l.source.at(lots), l.target.at(lots)]);
        detail.push(
            json!({"from":l.from,"to":l.to,"item":l.item,"rate":l.rate,"inferred":l.inferred}),
        );
    }
    let mut out = vec![];
    let (mut n, mut flow) = (0, 0.);
    for ((src, dst), (rates, points, detail)) in groups {
        let count = belts(&rates).max(1);
        let len = tree(&points) * count;
        n += len;
        flow += (len / count) as f64 * rates.values().sum::<f64>();
        out.push(json!({"source":src,"destination":dst,"rates":rates,"lines":count,"terminals":points,"length":len,"links":detail}));
    }
    (n, flow, out)
}

#[derive(Clone)]
pub(super) struct Intake {
    pub id: String,
    pub node: Node,
    pub plan: String,
    pub fluid: String,
    pub rate: f64,
    pub refining: bool,
}
pub(super) fn pump_sites(d: &Json) -> BTreeMap<String, Vec<Tile>> {
    let mut sites = BTreeMap::<String, Vec<Tile>>::new();
    if let Some(a) = d["assets"]["assets"].as_object() {
        for v in a
            .values()
            .filter(|v| matches!(v["name"].as_str(), Some("pumpjack" | "offshore-pump")))
        {
            let key = v["module_id"].as_str().unwrap_or_default().to_owned();
            sites.entry(key).or_default().push((
                number(&v["x"]) + number(&v["w"]) / 2,
                number(&v["y"]) + number(&v["h"]) / 2,
            ));
        }
    }
    sites
}

#[derive(Default)]
pub(super) struct Pipes {
    pub rows: Vec<Json>,
    pub total: i64,
    pub fields: usize,
    pub deficit: f64,
}
impl Pipes {
    fn add(&mut self, fluid: &str, kind: &str, points: Vec<Tile>) {
        let n = tree(&points);
        self.total += n;
        self.rows
            .push(json!({"fluid":fluid,"service":kind,"terminals":points,"length":n}));
    }
}

pub(super) fn water(d: &Demand, m: &Map, lots: Option<&[Lot]>) -> Pipes {
    let mut net = Pipes::default();
    let mut plans = BTreeMap::<String, Vec<Tile>>::new();
    for i in &d.intakes {
        if i.fluid != "water" || (lots.is_some() && i.refining) {
            continue;
        }
        plans
            .entry(i.plan.clone())
            .or_default()
            .push(lots.map_or(i.node.original, |l| i.node.at(l)));
    }
    for (id, mut points) in plans {
        let pump = if lots.is_none() {
            d.pumps
                .iter()
                .find(|(k, _)| {
                    k.split(':').next() == Some(&id) && k.contains("water") && !k.contains("power")
                })
                .or_else(|| {
                    d.pumps.iter().find(|(k, _)| {
                        k.starts_with(&format!("{id}:"))
                            && k.ends_with("chemical_raw")
                            && !k.contains(":in:")
                    })
                })
                .and_then(|(_, v)| v.first().copied())
        } else {
            None
        };
        let shore = pump.or_else(|| {
            m.shore
                .iter()
                .min_by_key(|&&s| points.iter().map(|&t| dist(s, t)).min())
                .copied()
        });
        if let Some(s) = shore {
            points.push(s)
        } else {
            net.deficit += 1.;
        }
        net.add("water", &id, points);
    }
    net
}

// Sources serving one field may share a header. Associate orphan branches
// with the nearest already supplied intake (e.g. buffer and manifold taps).
fn header(nets: &mut Vec<Vec<Tile>>, points: Vec<Tile>) {
    let mut merged = points;
    let mut k = 0;
    while k < nets.len() {
        if merged.iter().any(|p| nets[k].contains(p)) {
            merged.extend(nets.swap_remove(k));
            k = 0;
        } else {
            k += 1;
        }
    }
    merged.sort();
    merged.dedup();
    nets.push(merged);
}

pub(super) fn fixed_oil(d: &Demand, m: &Map, live: bool, net: &mut Pipes) {
    let mut available: Vec<_> = m.patches.iter().map(|p| p.capacity).collect();
    let mut networks = vec![];
    let mut fields = BTreeSet::new();
    let historic: Vec<Tile> = d
        .intakes
        .iter()
        .filter(|i| i.fluid == "crude-oil")
        .filter_map(|i| d.pumps.get(&i.id))
        .flatten()
        .copied()
        .collect();
    let mut joins = vec![];
    let mut remaining = d.oil;
    for i in d.intakes.iter().filter(|p| p.fluid == "crude-oil") {
        let mut ends = vec![i.node.original];
        if live {
            if let Some(wells) = d.pumps.get(&i.id) {
                ends.extend_from_slice(wells);
                // Same-field wells share their header in both layouts.
                loop {
                    let before = ends.len();
                    for &w in &historic {
                        if !ends.contains(&w)
                            && ends[1..]
                                .iter()
                                .any(|q| (q.0 - w.0).abs() <= 32 && (q.1 - w.1).abs() <= 32)
                        {
                            ends.push(w);
                        }
                    }
                    if ends.len() == before {
                        break;
                    }
                }
            } else {
                let tail = d
                    .historic_pipes
                    .iter()
                    .find(|r| r["id"] == i.id)
                    .and_then(|r| serde_json::from_value::<Tile>(r["tail"].clone()).ok())
                    .unwrap_or(i.node.original);
                joins.push((i.node.original, tail));
                continue;
            }
        } else {
            let mut need = i.rate;
            let mut rank: Vec<_> = m
                .patches
                .iter()
                .enumerate()
                .filter(|(_, p)| p.name == "crude-oil")
                .collect();
            let cost = |k:usize,p:&Patch| crate::logistics::fluid::wells::field_cost(
                dist(i.node.original,p.at) as f64, available[k], remaining * crate::logistics::fluid::MARGIN);
            rank.sort_by(|(j,a),(k,b)| cost(*j,a).total_cmp(&cost(*k,b)));
            remaining -= i.rate;
            for (k, p) in rank {
                if available[k] <= 0. {
                    continue;
                }
                let q = need.min(available[k]);
                need -= q;
                available[k] -= q;
                ends.extend_from_slice(&p.sites);
                fields.insert(k);
                if need < 1e-6 {
                    break;
                }
            }
            net.deficit += need.max(0.);
        }
        header(&mut networks, ends);
    }
    for (p, tail) in joins {
        if let Some(q) = networks
            .iter()
            .flatten()
            .copied()
            .min_by_key(|&q| dist(q, tail))
        {
            header(&mut networks, vec![q, p]);
        }
    }
    net.fields = if live {
        clustered(historic, 32).len()
    } else {
        fields.len()
    };
    for v in networks {
        net.add("crude-oil", "feed", v)
    }
}

pub(super) fn hub(net: &mut Pipes, d: &Demand, lots: &[Lot], site: &Refinery, m: &Map) {
    let center = site.center;
    let mut crude = vec![center];
    for &i in &site.fields {
        crude.extend_from_slice(&m.patches[i].sites);
    }
    let mut targets = BTreeMap::<String, Vec<Tile>>::new();
    for port in &d.intakes {
        match port.fluid.as_str() {
            "crude-oil" if !port.refining => crude.push(port.node.at(lots)),
            "heavy-oil" | "light-oil" | "petroleum-gas" => {
                targets
                    .entry(port.fluid.clone())
                    .or_insert_with(|| vec![center])
                    .push(port.node.at(lots));
            }
            _ => {}
        }
    }
    net.fields = site.fields.len();
    net.add("crude-oil", "hub", crude);
    net.add("water", "hub", vec![center, site.water]);
    for (name, points) in targets {
        net.add(&name, "distribution", points);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn branches_are_not_the_diameter() {
        assert_eq!(tree(&[(0, 0), (0, 5), (5, 0), (-5, 0)]), 15);
        assert_eq!(tree(&[(0, 0), (0, 5), (0, 5)]), 5);
    }
    #[test]
    fn cross_district_capacity_and_labs() {
        let a = Node {
            group: 0,
            offset: (0, 0),
            original: (0, 0),
        };
        let mut links = vec![];
        let l = Lot {
            at: (0, 0),
            width: 96,
            height: 96,
            cost: Cell::default(),
        };
        for item in ["red", "green", "blue"] {
            links.push(Link {
                source: a,
                target: Node { group: 1, ..a },
                item: item.into(),
                rate: 0.4,
                from: "p1".into(),
                to: "p5:lab".into(),
                inferred: false,
            });
        }
        let lots = [l, Lot { at: (100, 0), ..l }];
        assert_eq!(transfers(&links, &lots).0, 200);
        assert_eq!(transfers(&links[..2], &lots).0, 100);
        links[1].rate = 15.1;
        assert_eq!(transfers(&links[..2], &lots).0, 200);
        links[0].target = a;
        assert_eq!(transfers(&links[..1], &lots).0, 0);
    }
}
