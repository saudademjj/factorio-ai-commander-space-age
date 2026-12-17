//! 按模块内建筑坐标重建连接，地下端点的跨度按格计。
use super::*;

type Piece = (Tile, bool);
fn length(cells: &[Piece], reach: i64) -> i64 {
    let mut at = BTreeMap::<Tile, Vec<usize>>::new();
    let mut parent: Vec<_> = (0..cells.len()).collect();
    fn root(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            p[i] = p[p[i]];
            i = p[i]
        }
        i
    }
    for (i, &(t, _)) in cells.iter().enumerate() {
        at.entry(t).or_default().push(i)
    }
    let mut total = cells.len() as i64;
    for k in 1..=reach {
        for (i, &((x, y), buried)) in cells.iter().enumerate() {
            if !buried && k > 2 {
                continue;
            }
            for t in [(x + k, y), (x, y + k)] {
                for &j in at.get(&t).into_iter().flatten() {
                    if k > 2 && !cells[j].1 {
                        continue;
                    }
                    let a = root(&mut parent, i);
                    let b = root(&mut parent, j);
                    if a != b {
                        parent[a] = b;
                        total += k - 1
                    }
                }
            }
        }
    }
    total
}
pub(super) fn lengths(d: &Json) -> (BTreeMap<String, i64>, BTreeMap<String, i64>) {
    let mut belts = BTreeMap::<String, Vec<Piece>>::new();
    let mut pipes = BTreeMap::<String, Vec<Piece>>::new();
    for a in d["assets"]["assets"]
        .as_object()
        .into_iter()
        .flat_map(|v| v.values())
    {
        let name = a["name"].as_str().unwrap_or_default();
        let id = a["module_id"].as_str().unwrap_or_default();
        let tile = (number(&a["x"]), number(&a["y"]));
        if ["transport-belt", "underground-belt", "splitter"]
            .iter()
            .any(|s| name.ends_with(s))
        {
            belts
                .entry(id.into())
                .or_default()
                .push((tile, name.contains("underground")));
        } else if matches!(name, "pipe" | "pipe-to-ground" | "pump") {
            pipes
                .entry(id.into())
                .or_default()
                .push((tile, name.contains("ground")));
        }
    }
    let measured = |m: BTreeMap<String, Vec<Piece>>, reach| {
        m.into_iter().map(|(k, v)| (k, length(&v, reach))).collect()
    };
    (measured(belts, 9), measured(pipes, 11))
}
pub(super) fn feed(d: &Json, pipes: &BTreeMap<String, i64>) -> i64 {
    pipes
        .iter()
        .filter(|(k, _)| {
            (k.contains(":in") || k.ends_with("chemical_raw"))
                && d["plans"][k.split(':').next().unwrap()]["status"] != "abandoned"
        })
        .map(|(_, v)| v)
        .sum()
}

// 固定工业区和非发电矿线。只替换四个燃料入口和原油来源。
pub(super) fn compare(d: &Demand, m: &Map, reference: i64) -> Json {
    let mut net = routes::water(d, m, None);
    routes::fixed_oil(d, m, false, &mut net);
    let mut sites = vec![];
    let mut used = Vec::<Lot>::new();
    let mut old = 0;
    let mut new = 0;
    let mut remaining: Vec<_> = m.patches.iter().map(|p| p.capacity).collect();
    let belongs =
        |v: &Json, id: &str| v["id"].as_str().unwrap_or_default().split(":ext:").next() == Some(id);
    for f in d.groups.iter().flat_map(|g| &g.feeds) {
        if let Some(&coal) = f.rates.get("coal") {
            let Some(line) = d.baseline.iter().find(|v| belongs(v, &f.id)) else {
                continue;
            };
            let Some((k, _)) = m
                .patches
                .iter()
                .enumerate()
                .filter(|(_, p)| p.name == "coal")
                .min_by_key(|(_, p)| {
                    rows(&line["terminals"])
                        .iter()
                        .filter_map(|v| serde_json::from_value(v.clone()).ok())
                        .map(|t| dist(t, p.at))
                        .min()
                        .unwrap_or(i64::MAX)
                })
            else {
                continue;
            };
            remaining[k] = (remaining[k] - coal).max(0.);
        }
    }
    for f in &d.power {
        let rate = f.rates["coal"];
        let mut best = None;
        let prev = d
            .baseline
            .iter()
            .filter(|v| belongs(v, &f.id))
            .map(|v| number(&v["estimate"]))
            .sum::<i64>();
        old += prev;
        for &pt in &m.shore {
            let base = (pt.0.div_euclid(32) * 32, pt.1.div_euclid(32) * 32);
            let Some(lot) = m.lot(base, 64, 32) else {
                continue;
            };
            if used.iter().any(|b| b.overlaps(&lot))
                || d.groups
                    .iter()
                    .flat_map(|g| &g.feeds)
                    .any(|i| dist(i.original, pt) < 48)
            {
                continue;
            }
            for (k, p) in m
                .patches
                .iter()
                .enumerate()
                .filter(|(k, p)| p.name == "coal" && remaining[*k] >= rate)
            {
                let belt = dist(pt, p.at);
                if (pt.0 - p.at.0).abs().max((pt.1 - p.at.1).abs()) > 144 {
                    continue;
                }
                let price = super::super::power_site::score(
                    belt,
                    belt,
                    (dist(pt, f.original) + 6) / 7,
                    lot.work() / 16,
                    0,
                    0,
                );
                if best.is_none_or(|(cost, ..): (i64, usize, Tile, Lot, i64)| price < cost) {
                    best = Some((price, k, pt, lot, belt))
                }
            }
        }
        if let Some((_, k, pt, lot, belt)) = best {
            used.push(lot);
            remaining[k] -= rate;
            new += belt;
            sites.push(json!({"id":f.id,"shore":pt,"patch":m.patches[k].at,"estimate":belt,"previous":prev}));
        } else {
            new += prev;
            sites.push(json!({"id":f.id,"fallback":true,"estimate":prev}));
        }
    }
    let belts = d
        .baseline
        .iter()
        .map(|v| number(&v["estimate"]))
        .sum::<i64>()
        - old
        + new;
    let total = belts + net.total;
    json!({"estimate":total,"belts":belts,"pipes":net.total,"old_coal":old,"new_coal":new,"power_sites":sites,
        "pipe_routes":net.rows,"fields":net.fields,"missing_oil":net.deficit,"reduction":1.-total as f64/reference.max(1) as f64})
}
#[test]
fn well_budget_measures_buried_spans() {
    let cells = [
        ((0, 0), true),
        ((11, 0), true),
        ((12, 0), false),
        ((30, 0), false),
    ];
    assert_eq!(length(&cells, 11), 14);
    assert_eq!(length(&cells, 9), 4);
    let d = json!({"plans":{"p1":{"status":"abandoned"}}});
    assert_eq!(
        feed(
            &d,
            &[
                ("p1:x:in".into(), 30),
                ("p2:x:in".into(), 40),
                ("p2:manifold".into(), 5)
            ]
            .into_iter()
            .collect()
        ),
        40
    );
}
