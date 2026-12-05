//! Rust half of bench/planner-bench.py: times the ratio solver and the belt router in one process.
//!
//! Usage: cargo run --release --locked --example planner_bench -- <out dir>
//! Same cases, same output lines (label kind case median_us runs) and the same <out dir>/rust.json layout as the
//! Python script, so the results can be compared with `diff <(jq -S . out/python.json) <(jq -S . out/rust.json)`.
use fai::geometry::routers::belt_router::{FxSet, Router, DEFAULT_MAX_EXPAND};
use fai::geometry::solver::{solve, SolveRequest};
use fai::geometry::templates::base::{make, Entity, Tile, E, S};
use fai::rules::gamedata::{bundled_space_age, GameData};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Instant;

const ROUTE_SEEDS: [u64; 5] = [1, 2, 3, 4, 5];
const FIELD_W: i64 = 160;
const FIELD_H: i64 = 96;
const BLOCKS: [(&str, i64); 3] = [("assembling-machine-1", 3), ("stone-furnace", 2), ("wooden-chest", 1)];

fn solve_cases() -> Vec<SolveRequest> {
    let plain = |product: &str, rate: f64| SolveRequest::new(product, rate);
    let mut pu = plain("processing-unit", 1.0);
    pu.modules = "prod".into();
    pu.module_items = vec!["productivity-module-3".into(), "speed-module-3".into()];
    pu.beacons = 8;
    vec![
        plain("iron-gear-wheel", 2.0),
        plain("electronic-circuit", 15.0),
        pu,
        plain("utility-science-pack", 1.0),
        plain("low-density-structure", 2.0),
    ]
}

/// 64-bit LCG with the same integer steps as the Python half, so both build the same field.
struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Lcg {
        Lcg(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1))
    }
    fn below(&mut self, n: i64) -> i64 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % n as u64) as i64
    }
}

/// Obstacles for one route case: three south-running belt walls and up to 700 random machines and chests.
fn field(data: &GameData, seed: u64) -> (Vec<Entity>, Tile, Tile) {
    let mut rng = Lcg::new(seed);
    let mut occ: HashSet<Tile> = HashSet::new();
    let mut ents = Vec::new();
    let mut put = |name: &str, x: i64, y: i64, d: i64| {
        let e = make(data, name, x, y, d).expect("bundled entity");
        if !e.tiles().any(|t| occ.contains(&t)) {
            occ.extend(e.tiles());
            ents.push(e);
        }
    };
    for x in [40, 80, 120] {
        for y in 0..FIELD_H {
            put("transport-belt", x, y, S);
        }
    }
    for _ in 0..700 {
        let (name, size) = BLOCKS[rng.below(BLOCKS.len() as i64) as usize];
        let x = 2 + rng.below(FIELD_W - 3 - size);
        let y = rng.below(FIELD_H - size + 1);
        put(name, x, y, 0);
    }
    let start = (0, FIELD_H / 2);
    let goal = (FIELD_W - 1, (FIELD_H / 2 + 17 * seed as i64) % FIELD_H);
    (ents, start, goal)
}

/// Median wall time of one call in microseconds, after one warm-up call.
fn timed<T>(mut f: impl FnMut() -> T) -> (f64, usize) {
    std::hint::black_box(f());
    let mut times = Vec::new();
    let end = Instant::now() + std::time::Duration::from_secs(1);
    while times.len() < 5 || Instant::now() < end {
        let t0 = Instant::now();
        std::hint::black_box(f());
        times.push(t0.elapsed().as_nanos() as f64);
    }
    times.sort_by(|a, b| a.total_cmp(b));
    let n = times.len();
    let median = if n % 2 == 1 { times[n / 2] } else { (times[n / 2 - 1] + times[n / 2]) / 2.0 };
    (median / 1000.0, n)
}

fn main() {
    let out = std::path::PathBuf::from(std::env::args().nth(1).expect("usage: planner_bench <out dir>"));
    std::fs::create_dir_all(&out).expect("create out dir");
    let data = bundled_space_age();
    let mut solved: Vec<Value> = Vec::new();
    for (i, req) in solve_cases().iter().enumerate() {
        let (us, runs) = timed(|| solve(req, &data).expect("solve"));
        solved.push(serde_json::to_value(solve(req, &data).expect("solve")).expect("json"));
        println!("rust solve {i} {us:.1} {runs}");
    }
    let bounds = (0, 0, FIELD_W - 1, FIELD_H - 1);
    let none: FxSet<Tile> = FxSet::default();
    let mut routed: Vec<Value> = Vec::new();
    for seed in ROUTE_SEEDS {
        let (ents, start, goal) = field(&data, seed);
        let run = || {
            Router::new(&data, "transport-belt", &ents, bounds, &none, true)
                .expect("router")
                .route(start, E, goal, E, DEFAULT_MAX_EXPAND)
                .expect("route")
        };
        let (us, runs) = timed(run);
        let res = run();
        let entities: Vec<Value> = res.entities.iter().map(|e| json!([e.name, e.x, e.y, e.d, e.ug])).collect();
        routed.push(json!({
            "obstacles": ents.len(), "cost": res.cost, "belts": res.belts, "undergrounds": res.undergrounds,
            "entities": entities,
        }));
        println!("rust route {seed} {us:.1} {runs}");
    }
    let all = json!({"solve": solved, "route": routed});
    std::fs::write(out.join("rust.json"), serde_json::to_string(&all).expect("json")).expect("write rust.json");
}
