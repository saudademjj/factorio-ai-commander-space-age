//! 用等式线性规划计算机器数、物料流量和传送带占用。
//! 优先使用本机安装的 COPT 8；未安装或无可用授权时自动改用内置 HiGHS。

use crate::core::utils::{fmt_g, Error, Result};
use crate::rules::gamedata::{GameData, Machine, Recipe, BEACON, BEACON_KW};
use crate::rules::surface_ctx::canonical_planet;
use indexmap::IndexMap;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};

pub const CRAFTING_CATS: [&str; 3] = ["crafting", "advanced-crafting", "crafting-with-fluid"];
pub const IGNORED_CATS: [&str; 3] = ["parameters", "recycling", "recycling-or-hand-crafting"];
pub const SA_MACHINE_ORDER: [&str; 6] = ["foundry", "electromagnetic-plant", "biochamber", "cryogenic-plant", "crusher", "captive-biter-spawner"];
pub const EPS: f64 = 1e-9;

pub fn solver_err(msg: String) -> Error {
    Error::Named("SolverError".into(), msg)
}

pub fn assembler_by_speed(s: f64) -> Option<&'static str> {
    if s == 0.5 {
        Some("assembling-machine-1")
    } else if s == 0.75 {
        Some("assembling-machine-2")
    } else if s == 1.25 {
        Some("assembling-machine-3")
    } else {
        None
    }
}

fn planet_native_raw(planet: &str) -> Option<Vec<&'static str>> {
    Some(match planet {
        "nauvis" => vec!["water", "iron-ore", "copper-ore", "coal", "stone", "uranium-ore", "crude-oil", "wood", "raw-fish"],
        "vulcanus" => vec!["lava", "tungsten-ore", "calcite", "coal", "sulfuric-acid"],
        "fulgora" => vec!["scrap", "heavy-oil", "holmium-ore", "ice", "stone"],
        "gleba" => vec!["water", "stone", "yumako", "jellynut", "spoilage", "wood", "iron-ore", "copper-ore"],
        "aquilo" => vec![
            "ammoniacal-solution",
            "fluorine",
            "lithium-brine",
            "crude-oil",
            "holmium-plate",
            "low-density-structure",
            "processing-unit",
            "tungsten-plate",
            "tungsten-carbide",
            "superconductor",
            "carbon-fiber",
            "refined-concrete",
            "barrel",
        ],
        "space-platform" => vec!["carbonic-asteroid-chunk", "metallic-asteroid-chunk", "oxide-asteroid-chunk", "promethium-asteroid-chunk"],
        _ => return None,
    })
}

const FULGORA_SCRAP: [&str; 15] = [
    "holmium-ore", "ice", "stone", "solid-fuel", "concrete", "iron-gear-wheel", "steel-plate", "battery", "copper-cable", "advanced-circuit",
    "processing-unit", "low-density-structure", "iron-plate", "copper-plate", "plastic-bar",
];
const SA_HARVESTABLE: [&str; 13] = [
    "lava", "ammoniacal-solution", "holmium-ore", "yumako", "jellynut", "wood", "raw-fish", "spoilage", "depleted-uranium-fuel-cell",
    "carbonic-asteroid-chunk", "metallic-asteroid-chunk", "oxide-asteroid-chunk", "promethium-asteroid-chunk",
];

/// 组装机：名字或速度。
#[derive(Debug, Clone)]
pub enum Assembler {
    Name(String),
    Speed(f64),
}

#[derive(Debug, Clone)]
pub struct SolveRequest {
    pub product: String,
    pub rate: f64,
    pub assembler: Assembler,
    pub furnace: String,
    pub belt: f64,
    pub inputs: Vec<String>,
    pub recipe_overrides: IndexMap<String, String>,
    pub exclude_recipes: Vec<String>,
    pub fuel: String,
    pub inserter_stack: i64,
    pub modules: String,
    pub module_items: Vec<String>,
    pub module_overrides: IndexMap<String, Vec<String>>,
    pub beacons: i64,
    pub beacon_modules: Vec<String>,
    pub surface: Option<String>,
    pub use_sa_machines: bool,
    pub prefer_sa_machines: bool,
    pub unlocked_machines: Option<HashSet<String>>,
}

impl SolveRequest {
    pub fn new(product: &str, rate: f64) -> SolveRequest {
        SolveRequest {
            product: product.into(),
            rate,
            assembler: Assembler::Speed(0.75),
            furnace: "stone-furnace".into(),
            belt: 15.0,
            inputs: vec![],
            recipe_overrides: IndexMap::new(),
            exclude_recipes: vec![],
            fuel: "coal".into(),
            inserter_stack: 1,
            modules: "none".into(),
            module_items: vec![],
            module_overrides: IndexMap::new(),
            beacons: 0,
            beacon_modules: vec![],
            surface: None,
            use_sa_machines: true,
            prefer_sa_machines: false,
            unlocked_machines: None,
        }
    }
    pub fn validate(&self) -> Result<()> {
        if !self.rate.is_finite() || self.rate <= 0.0 {
            return Err(Error::Value("1 validation error for SolveRequest\nrate\n  Input should be greater than 0".into()));
        }
        if let Assembler::Speed(s) = self.assembler {
            if assembler_by_speed(s).is_none() {
                return Err(Error::Value("1 validation error for SolveRequest\nassembler\n  Value error, 组装机速度只能是 [0.5, 0.75, 1.25]".into()));
            }
        }
        if self.inserter_stack < 1 || self.beacons < 0 {
            return Err(Error::Value("1 validation error for SolveRequest".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Step {
    pub recipe: String,
    pub machine: String,
    pub crafts_per_s: f64,
    pub machines_exact: f64,
    pub machines: i64,
    pub inputs: IndexMap<String, f64>,
    pub outputs: IndexMap<String, f64>,
    pub power_kw: f64,
    pub fuel_per_s: f64,
    pub modules: Vec<String>,
    pub beacons: i64,
    pub beacon_modules: Vec<String>,
    pub speed_mult: f64,
    pub prod: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BeltUsage {
    pub item: String,
    pub rate: f64,
    pub belt: String,
    pub capacity: f64,
    pub utilization: f64,
    pub over: bool,
    pub belts_needed: i64,
    pub advice: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SolveResult {
    pub product: String,
    pub rate: f64,
    pub steps: Vec<Step>,
    pub raw_inputs: IndexMap<String, f64>,
    pub byproducts: IndexMap<String, f64>,
    pub belts: Vec<BeltUsage>,
    pub total_machines: IndexMap<String, i64>,
    pub power_kw: f64,
    pub fuel: IndexMap<String, f64>,
    pub warnings: Vec<String>,
}

impl SolveResult {
    pub fn step(&self, recipe: &str) -> Option<&Step> {
        self.steps.iter().find(|s| s.recipe == recipe)
    }
}

fn assembler_name(data: &GameData, a: &Assembler) -> Result<String> {
    let name = match a {
        Assembler::Speed(s) => assembler_by_speed(*s).unwrap_or("assembling-machine-2").to_string(),
        Assembler::Name(n) => n.clone(),
    };
    match data.machines.get(&name) {
        Some(m) if m.kind == "assembling-machine" => Ok(name),
        _ => Err(solver_err(format!("不是组装机: {}", name))),
    }
}

fn machine_ok_on(data: &GameData, m: &Machine, surface: Option<&str>) -> bool {
    surface.map(|s| data.conditions_met(&m.surface_conditions, s)).unwrap_or(true)
}

pub fn machine_for(data: &GameData, recipe: &Recipe, assembler: &str, furnace: &str, warnings: &mut Vec<String>, surface: Option<&str>, use_sa: bool, prefer_sa: bool) -> Result<String> {
    choose_machine(data, recipe, assembler, furnace, warnings, surface, use_sa, prefer_sa, |_| true)
}

fn choose_machine(
    data: &GameData, recipe: &Recipe, assembler: &str, furnace: &str,
    warnings: &mut Vec<String>, surface: Option<&str>, use_sa: bool, prefer_sa: bool,
    available: impl Fn(&str) -> bool,
) -> Result<String> {
    let cats: Vec<&String> = recipe.categories.iter().filter(|c| !IGNORED_CATS.contains(&c.as_str())).collect();
    if cats.is_empty() {
        return Err(solver_err(format!("配方 {} 没有可用的制造类别", recipe.name)));
    }
    let has = |m: &Machine| cats.iter().any(|c| m.categories.contains(c));
    let is_aquilo = surface.is_some_and(|s| canonical_planet(s) == "aquilo");
    let pick_sa = |allow_self: bool| -> Option<String> {
        if !use_sa || data.sa_machines.is_empty() {
            return None;
        }
        let mut ordered: Vec<String> = SA_MACHINE_ORDER.iter().filter(|n| data.sa_machines.contains_key(**n)).map(|s| s.to_string()).collect();
        let mut rest: Vec<String> = data.sa_machines.keys().filter(|n| !SA_MACHINE_ORDER.contains(&n.as_str())).cloned().collect();
        rest.sort();
        ordered.extend(rest);
        for name in ordered {
            let m = &data.sa_machines[&name];
            if ["mining-drill", "lab", "agricultural-tower"].contains(&m.kind.as_str()) {
                continue;
            }
            // Never self-bootstrap a solid-only Space Age machine with itself (e.g. crafting the
            // first cryogenic-plant inside a cryogenic-plant) when an assembler can craft it.
            let has_fluid = recipe
                .ingredients
                .iter()
                .chain(&recipe.products)
                .any(|a| a.kind == "fluid");
            if is_aquilo && !allow_self && !has_fluid && recipe.products.iter().any(|p| p.name == name) {
                continue;
            }
            if name == "biochamber"
                && surface.is_some_and(|s| canonical_planet(s) != "gleba")
                && cats.iter().any(|c| c.as_str() != "organic" && c.as_str() != "organic-or-hand-crafting")
            {
                continue;
            }
            if available(&name) && has(m) && machine_ok_on(data, m, surface) {
                return Some(name);
            }
        }
        None
    };
    if prefer_sa {
        if let Some(s) = pick_sa(false) {
            return Ok(s);
        }
    }
    if cats.iter().any(|c| CRAFTING_CATS.contains(&c.as_str()))
        || (is_aquilo && data.machines.get(assembler).is_some_and(&has))
    {
        if let Some(m) = data.machines.get(assembler) {
            if available(assembler) && has(m) && machine_ok_on(data, m, surface) {
                return Ok(assembler.into());
            }
        }
        for name in ["assembling-machine-2", "assembling-machine-3"] {
            if let Some(m) = data.machines.get(name) {
                if available(name) && has(m) && machine_ok_on(data, m, surface) {
                    warnings.push(format!("{} 需要流体，{} 做不了，改用 {}", recipe.name, assembler, name));
                    return Ok(name.into());
                }
            }
        }
    }
    if cats.iter().any(|c| c.as_str() == "smelting") {
        match data.machines.get(furnace) {
            Some(m) if m.categories.iter().any(|c| c == "smelting") => {
                if available(furnace) && machine_ok_on(data, m, surface) {
                    return Ok(furnace.into());
                }
            }
            _ => return Err(solver_err(format!("不是熔炉: {}", furnace))),
        }
    }
    for (name, m) in &data.machines {
        if m.kind != "mining-drill" && available(name) && has(m) && machine_ok_on(data, m, surface) {
            return Ok(name.clone());
        }
    }
    if let Some(s) = pick_sa(true) {
        return Ok(s);
    }
    let cl: Vec<String> = cats.iter().map(|c| format!("'{}'", c)).collect();
    Err(solver_err(format!("配方 {} 的类别 [{}] 没有机器能做", recipe.name, cl.join(", "))))
}

fn planned_machine(
    data: &GameData, recipe: &Recipe, assembler: &str, request: &SolveRequest,
    warnings: &mut Vec<String>, prefer_sa: bool,
) -> Result<String> {
    let surface = request.surface.as_deref();
    if let Some(unlocked) = &request.unlocked_machines {
        if let Ok(machine) = choose_machine(
            data, recipe, assembler, &request.furnace, warnings, surface,
            request.use_sa_machines, prefer_sa, |name| unlocked.contains(name),
        ) {
            return Ok(machine);
        }
    }
    machine_for(data, recipe, assembler, &request.furnace, warnings, surface, request.use_sa_machines, prefer_sa)
}

pub fn step_modules(req: &SolveRequest, data: &GameData, recipe: &str, machine: &str) -> Result<Vec<String>> {
    if let Some(mods) = req.module_overrides.get(recipe) {
        for m in mods {
            if !data.module_fits(m, machine, Some(recipe)) {
                return Err(solver_err(format!("{} 不能装进做 {} 的 {}", m, recipe, machine)));
            }
        }
        let slots = data.machine_of(machine).map(|m| m.module_slots).unwrap_or(0);
        if mods.len() as i64 > slots {
            return Err(solver_err(format!("{} 只有 {} 个插件槽，{} 指定了 {} 个", machine, slots, recipe, mods.len())));
        }
        return Ok(mods.clone());
    }
    data.pick_modules(machine, Some(recipe), &req.modules, &req.module_items)
}

fn usable(r: &Recipe, target: &str) -> bool {
    if r.categories.iter().all(|c| IGNORED_CATS.contains(&c.as_str())) {
        return false;
    }
    let any_barrel = r.ingredients.iter().chain(r.products.iter()).any(|a| a.name.ends_with("-barrel"));
    !(any_barrel && !target.ends_with("-barrel"))
}

fn raw_boundary(req: &SolveRequest, data: &GameData) -> BTreeSet<String> {
    let mut base: BTreeSet<String>;
    if let Some(surface) = &req.surface {
        let planet = canonical_planet(surface);
        base = match planet_native_raw(&planet) {
            Some(v) => v.iter().map(|s| s.to_string()).collect(),
            None => {
                let mut r = data.raw_resources();
                r.remove("sulfuric-acid");
                r
            }
        };
        if planet == "fulgora" {
            base.extend(FULGORA_SCRAP.iter().filter(|s| **s != req.product).map(|s| s.to_string()));
        }
        if base.contains(&req.product)
            && data.recipes.values().any(|r| usable(r, &req.product) && data.recipe_allowed_on(&r.name, surface) && r.net(0.0).get(&req.product).copied().unwrap_or(0.0) > 0.0)
        {
            base.remove(&req.product);
        }
    } else {
        base = data.raw_resources();
        if data.recipes.contains_key("sulfuric-acid") {
            base.remove("sulfuric-acid");
        }
        if !data.sa_machines.is_empty() {
            base.extend(SA_HARVESTABLE.iter().map(|s| s.to_string()));
            if base.contains(&req.product) && data.recipes.values().any(|r| usable(r, &req.product) && r.net(0.0).get(&req.product).copied().unwrap_or(0.0) > 0.0) {
                base.remove(&req.product);
            }
        }
    }
    for item in req.recipe_overrides.keys() {
        base.remove(item);
    }
    base.extend(req.inputs.iter().cloned());
    base
}

/// COPT 报告的模型状态错误：换求解器结果相同，不触发 HiGHS 兜底。
fn is_model_status(err: &str) -> bool {
    matches!(err, "约束不可行" | "目标无界" | "约束不可行或目标无界") || err.starts_with("状态码")
}

/// 首次 COPT 环境/授权失败的原因；记录后本进程不再尝试 COPT。
static COPT_UNAVAILABLE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn copt_solver() -> std::result::Result<&'static copt::Solver, String> {
    static SOLVER: std::sync::OnceLock<std::result::Result<copt::Solver, String>> =
        std::sync::OnceLock::new();
    if let Some(reason) = COPT_UNAVAILABLE.get() {
        return Err(reason.clone());
    }
    SOLVER.get_or_init(copt::Solver::installed).as_ref().map_err(String::clone)
}

fn copt_eq(cost: &[f64], a_cols: &[Vec<(usize, f64)>], b: &[f64]) -> std::result::Result<Vec<f64>, String> {
    let solved = copt_solver().and_then(|solver| solver.solve_eq(cost, a_cols, b));
    if let Err(err) = &solved {
        if !is_model_status(err) {
            let _ = COPT_UNAVAILABLE.set(err.clone());
        }
    }
    solved
}

/// 内置 HiGHS：未安装 COPT 或 COPT 无可用授权时的兜底求解器。
fn highs_eq(cost: &[f64], a_cols: &[Vec<(usize, f64)>], b: &[f64]) -> std::result::Result<Vec<f64>, String> {
    use highs::{HighsModelStatus, RowProblem, Sense};
    let mut pb = RowProblem::default();
    let cols: Vec<highs::Col> = cost.iter().map(|c| pb.add_column(*c, 0.0..)).collect();
    let mut rows: Vec<Vec<(highs::Col, f64)>> = vec![Vec::new(); b.len()];
    for (j, col) in a_cols.iter().enumerate() {
        for (i, v) in col {
            if *v != 0.0 {
                rows[*i].push((cols[j], *v));
            }
        }
    }
    for (i, r) in rows.iter().enumerate() {
        pb.add_row(b[i]..=b[i], r);
    }
    let mut model = pb.optimise(Sense::Minimise);
    model.set_option("output_flag", false);
    model.set_option("log_to_console", false);
    model.set_option("threads", 1);
    let solved = model.solve();
    match solved.status() {
        HighsModelStatus::Optimal => Ok(solved.get_solution().columns().to_vec()),
        HighsModelStatus::Infeasible => Err("约束不可行".into()),
        HighsModelStatus::Unbounded => Err("目标无界".into()),
        HighsModelStatus::UnboundedOrInfeasible => Err("约束不可行或目标无界".into()),
        other => Err(format!("HiGHS 状态 {other:?}")),
    }
}

/// `FAI_SOLVER` 可强制 `copt` 或 `highs`；默认 `auto`：优先 COPT，环境或授权不可用时改用内置 HiGHS。
fn solver_choice() -> String {
    std::env::var("FAI_SOLVER").unwrap_or_default().trim().to_ascii_lowercase()
}

/// 最小化 c·x，约束 A x = b、x ≥ 0。返回 x。
fn linprog_eq(cost: &[f64], a_cols: &[Vec<(usize, f64)>], b: &[f64]) -> std::result::Result<Vec<f64>, String> {
    match solver_choice().as_str() {
        "highs" => highs_eq(cost, a_cols, b),
        "copt" => copt_eq(cost, a_cols, b),
        _ => match copt_eq(cost, a_cols, b) {
            Err(err) if !is_model_status(&err) => highs_eq(cost, a_cols, b)
                .map_err(|fallback| format!("COPT 不可用（{err}），HiGHS 兜底也失败：{fallback}")),
            solved => solved,
        },
    }
}

pub fn solve(req: &SolveRequest, data: &GameData) -> Result<SolveResult> {
    req.validate()?;
    solve_demands(req, &IndexMap::from([(req.product.clone(), req.rate)]), data, false)
}

/// Jointly solve several final cargo rates so shared intermediates are counted
/// once. The request provides equipment and recipe preferences; only the
/// demand map defines which items must be produced and at what rates.
pub(crate) fn solve_cargo(
    req: &SolveRequest,
    demands: &IndexMap<String, f64>,
    data: &GameData,
) -> Result<SolveResult> {
    req.validate()?;
    solve_demands(req, demands, data, true)
}

pub(crate) fn solve_closed_oil(req: &SolveRequest, data: &GameData) -> Result<SolveResult> {
    req.validate()?;
    solve_demands(req, &IndexMap::from([(req.product.clone(), req.rate)]), data, true)
}

fn solve_demands(
    req: &SolveRequest,
    demands: &IndexMap<String, f64>,
    data: &GameData,
    balance_oil: bool,
) -> Result<SolveResult> {
    if demands.is_empty()
        || demands.values().any(|rate| !rate.is_finite() || *rate <= 0.0)
    {
        return Err(Error::Value("产物需求必须含有有限的正速率".into()));
    }
    let scale = demands.values().copied().fold(0.0, f64::max);
    let mut warnings: Vec<String> = Vec::new();
    let assembler = assembler_name(data, &req.assembler)?;
    let mut boundary = demands.keys().fold(None::<BTreeSet<String>>, |boundary, product| {
        let target = SolveRequest { product: product.clone(), ..req.clone() };
        let allowed = raw_boundary(&target, data);
        Some(match boundary {
            None => allowed,
            Some(existing) => existing.intersection(&allowed).cloned().collect(),
        })
    }).unwrap_or_default();
    let usable_for_demand = |recipe: &Recipe| demands.keys().any(|item| usable(recipe, item));
    for product in demands.keys() {
        if boundary.contains(product) {
            return Err(solver_err(format!("{product} 在输入边界里，不需要生产")));
        }
    }
    let surf = req.surface.as_deref();
    let prefer_sa = req.prefer_sa_machines || surf.map(|s| canonical_planet(s) != "nauvis").unwrap_or(false);
    let mut raw_cands: Vec<(&Recipe, String)> = Vec::new();
    for r in data.recipes.values() {
        if req.exclude_recipes.contains(&r.name) || !usable_for_demand(r) {
            continue;
        }
        if let Some(s) = surf {
            if !data.recipe_allowed_on(&r.name, s) {
                continue;
            }
        }
        let net = r.net(0.0);
        // A supplied item may also be a byproduct of another required output.
        if net.iter().filter(|(_, rate)| **rate > 0.0).all(|(item, _)| boundary.contains(item)) {
            continue;
        }
        if req.recipe_overrides.iter().any(|(it, rn)| net.get(it).copied().unwrap_or(0.0) > 0.0 && *rn != r.name) {
            continue;
        }
        let mut sink = Vec::new();
        if let Ok(m) = planned_machine(data, r, &assembler, req, &mut sink, prefer_sa) {
            raw_cands.push((r, m));
        }
    }
    let cands: Vec<(&Recipe, String)> = if prefer_sa {
        raw_cands
    } else {
        let mut vanilla: HashSet<String> = HashSet::new();
        for (r, m) in &raw_cands {
            if data.machines.contains_key(m) && !r.name.starts_with("empty-") {
                for (k, v) in r.net(0.0) {
                    if v > 0.0 {
                        vanilla.insert(k);
                    }
                }
            }
        }
        let ov: HashSet<&String> = req.recipe_overrides.values().collect();
        raw_cands
            .into_iter()
            .filter(|(r, m)| data.machines.contains_key(m) || ov.contains(&r.name) || r.net(0.0).iter().any(|(k, v)| *v > 0.0 && !vanilla.contains(k)))
            .collect()
    };
    for rn in req.recipe_overrides.values() {
        if !data.recipes.contains_key(rn) {
            return Err(solver_err(format!("指定的配方不存在: {}", rn)));
        }
    }
    let mut producers: IndexMap<String, Vec<usize>> = IndexMap::new();
    for (idx, (r, _)) in cands.iter().enumerate() {
        for (k, v) in r.net(0.0) {
            if v > 0.0 {
                producers.entry(k).or_default().push(idx);
            }
        }
    }
    let mut keep: BTreeSet<usize> = BTreeSet::new();
    let mut offworld_inputs = BTreeSet::new();
    let mut todo: Vec<_> = demands.keys().cloned().collect();
    let mut seen: HashSet<String> = HashSet::new();
    while let Some(it) = todo.pop() {
        if seen.contains(&it) || boundary.contains(&it) {
            continue;
        }
        seen.insert(it.clone());
        let prods = producers.get(&it).cloned().unwrap_or_default();
        if prods.is_empty() {
            if surf.is_some() && !demands.contains_key(&it) {
                boundary.insert(it.clone());
                offworld_inputs.insert(it);
            }
            continue;
        }
        for idx in prods {
            if keep.insert(idx) {
                todo.extend(cands[idx].0.ingredients.iter().map(|a| a.name.clone()));
            }
        }
    }
    for product in demands.keys() {
        if producers.get(product).is_some_and(|ids| ids.iter().any(|i| keep.contains(i))) {
            continue;
        }
        if let Some(s) = surf {
            if data.recipes.values().any(|r| usable(r, product) && r.net(0.0).get(product).copied().unwrap_or(0.0) > 0.0) {
                return Err(solver_err(format!("{product} 不能在 {s} 上生产（受行星表面条件或机器限制）")));
            }
        }
        let mut ins = req.inputs.clone();
        ins.sort();
        let il: Vec<String> = ins.iter().map(|s| format!("'{}'", s)).collect();
        return Err(solver_err(format!("没有能生产 {product} 的配方（输入边界 [{}]）", il.join(", "))));
    }
    let mut kept: Vec<usize> = keep.into_iter().collect();
    kept.sort_by(|a, b| cands[*a].0.name.cmp(&cands[*b].0.name));
    let chosen: Vec<(&Recipe, String)> = kept.iter().map(|i| (cands[*i].0, cands[*i].1.clone())).collect();
    let mods: Vec<Vec<String>> = chosen.iter().map(|(r, m)| step_modules(req, data, &r.name, m)).collect::<Result<_>>()?;
    let bmods: Vec<String> = if !req.beacon_modules.is_empty() {
        req.beacon_modules.clone()
    } else if req.beacons > 0 {
        data.pick_beacon_modules(&req.module_items, if req.modules == "efficiency" { "efficiency" } else { "speed" })
    } else {
        vec![]
    };
    let bcounts: Vec<i64> = chosen.iter().map(|(_, m)| if req.beacons > 0 && !bmods.is_empty() && data.can_beacon(m) { req.beacons } else { 0 }).collect();
    let mut effs = Vec::new();
    for ((md, nb), (r, m)) in mods.iter().zip(bcounts.iter()).zip(chosen.iter()) {
        let bm: &[String] = if *nb > 0 { &bmods } else { &[] };
        effs.push(data.effect(md, Some(m), Some(&r.name), bm, None, *nb as usize)?);
    }
    let nets: Vec<IndexMap<String, f64>> = chosen.iter().zip(effs.iter()).map(|((r, _), e)| r.net(e.productivity)).collect();
    let mut items_set: BTreeSet<String> = nets.iter().flat_map(|n| n.keys().cloned()).collect();
    items_set.extend(demands.keys().cloned());
    let items: Vec<String> = items_set.into_iter().collect();
    let imports: Vec<String> = items.iter().filter(|i| boundary.contains(*i)).cloned().collect();
    let row: IndexMap<&String, usize> = items.iter().enumerate().map(|(i, it)| (it, i)).collect();
    let (nr, ni) = (chosen.len(), imports.len());
    let mut a_cols: Vec<Vec<(usize, f64)>> = Vec::new();
    for nt in &nets {
        a_cols.push(nt.iter().map(|(k, v)| (row[k], *v)).collect());
    }
    for it in &imports {
        a_cols.push(vec![(row[it], 1.0)]);
    }
    let oil_rows = |item: &str| matches!(item, "heavy-oil" | "light-oil" | "petroleum-gas");
    // Oil boxes cannot discard surplus (a full byproduct box stalls all
    // refinery products). When planning cargo, every unit of these oils
    // must have a modeled consumer or an explicit requested export.
    let disposable: Vec<_> = items.iter().enumerate()
        .filter(|(_, item)| !balance_oil || !oil_rows(item))
        .collect();
    for (i, _) in &disposable {
        a_cols.push(vec![(*i, -1.0)]);
    }
    let mut demand = vec![0.0; items.len()];
    // Normalize demand so a small production target is not swallowed by the LP tolerance.
    for (product, rate) in demands {
        demand[row[product]] = rate / scale;
    }
    let mut cost: Vec<f64> = chosen
        .iter()
        .zip(effs.iter())
        .map(|((r, m), e)| r.time / (data.machine_of(m).map(|x| x.speed).unwrap_or(1.0) * e.speed_mult()).max(1e-6) + 1e-3)
        .collect();
    cost.extend(std::iter::repeat(1e-3).take(ni));
    cost.extend(disposable.iter().map(|(_, it)| if data.is_fluid(it) { 0.1 } else { 0.01 }));
    let mut x = linprog_eq(&cost, &a_cols, &demand).map_err(|msg| match surf {
        Some(s) => solver_err(format!("求解失败（{s}）: COPT {msg}")),
        None => solver_err(format!("求解失败: COPT {msg}")),
    })?;
    x.iter_mut().for_each(|flow| *flow *= scale);
    let mut steps: Vec<Step> = Vec::new();
    let mut fuel_by: IndexMap<String, f64> = IndexMap::new();
    for (j, (r, m)) in chosen.iter().enumerate() {
        let c = x[j];
        if c <= EPS {
            continue;
        }
        let mach = data.machine_of(m).ok_or_else(|| Error::Key(m.clone()))?;
        let ef = &effs[j];
        let exact = c * r.time / (mach.speed * ef.speed_mult());
        let n = (exact - 1e-7).ceil() as i64;
        planned_machine(data, r, &assembler, req, &mut warnings, prefer_sa)?;
        let mut st = Step {
            recipe: r.name.clone(),
            machine: m.clone(),
            crafts_per_s: c,
            machines_exact: exact,
            machines: n,
            inputs: r.ingredients.iter().map(|i| (i.name.clone(), i.amount * c)).collect(),
            outputs: r.gross(ef.productivity).into_iter().map(|(k, v)| (k, v * c)).collect(),
            power_kw: 0.0,
            fuel_per_s: 0.0,
            modules: mods[j].clone(),
            beacons: bcounts[j],
            beacon_modules: if bcounts[j] > 0 { bmods.clone() } else { vec![] },
            speed_mult: ef.speed_mult(),
            prod: ef.productivity,
        };
        if let Some(pw) = mach.power_w.filter(|p| *p != 0.0) {
            if mach.energy == "electric" {
                st.power_kw = pw * ef.power_mult() * n as f64 / 1000.0;
            } else {
                let (fname, fval) = if mach.fuel_categories.iter().any(|c| c == "nutrients") {
                    ("nutrients".to_string(), data.fuel_values.get("nutrients").copied().unwrap_or(2_000_000.0))
                } else if mach.fuel_categories.iter().any(|c| c == "food") {
                    ("bioflux".to_string(), data.fuel_values.get("bioflux").copied().unwrap_or(6_000_000.0))
                } else {
                    (req.fuel.clone(), *data.fuel_values.get(&req.fuel).ok_or_else(|| Error::Key(req.fuel.clone()))?)
                };
                st.fuel_per_s = pw * ef.power_mult() * exact / fval;
                *fuel_by.entry(fname).or_insert(0.0) += st.fuel_per_s;
            }
        }
        steps.push(st);
    }
    steps.sort_by(|a, b| a.recipe.cmp(&b.recipe));
    let mut flow_net = vec![0.0; items.len()];
    for j in 0..nr {
        for (i, v) in &a_cols[j] {
            flow_net[*i] += v * x[j];
        }
    }
    let raw: IndexMap<String, f64> = imports.iter().enumerate().filter(|(j, _)| x[nr + j] > EPS).map(|(j, it)| (it.clone(), x[nr + j])).collect();
    if let Some(surface) = surf {
        warnings.extend(offworld_inputs.iter().filter(|item| raw.contains_key(*item)).map(|item|
            format!("星际进口 {item}（无法在 {surface} 本地生产，需由太空平台运入）")));
    }
    if demands.len() > 1 {
        // Check delivered flows after dropping negligible recipe steps; a
        // small secondary target must not disappear into the LP tolerance.
        for (item, rate) in demands {
            let delivered = steps.iter().map(|step| {
                step.outputs.get(item).copied().unwrap_or(0.0)
                    - step.inputs.get(item).copied().unwrap_or(0.0)
            }).sum::<f64>();
            if !delivered.is_finite() || delivered < rate * (1.0 - 1e-5) {
                return Err(solver_err(format!("{item} 未达到联合求解的目标产率 {rate}")));
            }
        }
    }
    let byp: IndexMap<String, f64> = items
        .iter()
        .filter(|it| !demands.contains_key(*it) && !raw.contains_key(*it) && flow_net[row[it]] > 1e-7)
        .map(|it| (it.clone(), flow_net[row[it]]))
        .collect();
    let belt_name = data.belt_by_throughput(req.belt)?;
    let cap = data.belts[&belt_name].items_per_s;
    let mut prod: BTreeMap<String, f64> = BTreeMap::new();
    let mut cons: BTreeMap<String, f64> = BTreeMap::new();
    for s in &steps {
        for (k, v) in &s.outputs {
            *prod.entry(k.clone()).or_insert(0.0) += v;
        }
        for (k, v) in &s.inputs {
            *cons.entry(k.clone()).or_insert(0.0) += v;
        }
    }
    for (k, v) in &raw {
        *prod.entry(k.clone()).or_insert(0.0) += v;
    }
    let all: BTreeSet<String> = prod.keys().chain(cons.keys()).cloned().collect();
    let mut belts = Vec::new();
    for it in all {
        if data.is_fluid(&it) {
            continue;
        }
        let rate = prod.get(&it).copied().unwrap_or(0.0).max(cons.get(&it).copied().unwrap_or(0.0));
        let u = rate / cap;
        let mut bu = BeltUsage { item: it.clone(), rate, belt: belt_name.clone(), capacity: cap, utilization: u, over: u > 1.0 + 1e-9, belts_needed: 1.max((u - 1e-9).ceil() as i64), advice: String::new() };
        if bu.over {
            let required = rate - EPS;
            let better = data.belt_for_rate(required);
            let fits = data.belts[&better].items_per_s >= required;
            bu.advice = format!(
                "超过一条 {}（{}/{} = {:.0}%），需要 {} 条{}",
                belt_name,
                fmt_g(rate, 6),
                fmt_g(cap, 6),
                u * 100.0,
                bu.belts_needed,
                if fits { format!("，或升级到 {}", better) } else { String::new() }
            );
            warnings.push(format!("{}: {}", it, bu.advice));
        }
        belts.push(bu);
    }
    let mut total: IndexMap<String, i64> = IndexMap::new();
    let mut beacon_total = 0i64;
    for s in &steps {
        *total.entry(s.machine.clone()).or_insert(0) += s.machines;
        if s.beacons > 0 {
            beacon_total += ((s.machines + 2) / 3) * s.beacons;
        }
    }
    if beacon_total > 0 {
        total.insert(BEACON.into(), beacon_total);
    }
    let ws: BTreeSet<String> = warnings.into_iter().collect();
    Ok(SolveResult {
        product: req.product.clone(),
        rate: req.rate,
        power_kw: steps.iter().map(|s| s.power_kw).sum::<f64>() + beacon_total as f64 * BEACON_KW,
        steps,
        raw_inputs: raw,
        byproducts: byp,
        belts,
        total_machines: total,
        fuel: fuel_by,
        warnings: ws.into_iter().collect(),
    })
}

pub fn calculate_production(
    product: &str,
    rate: f64,
    assembler: Assembler,
    belt: f64,
    inputs: &[String],
    furnace: &str,
    data: &GameData,
    modules: &str,
    module_items: &[String],
    beacons: i64,
    surface: Option<&str>,
    prefer_sa_machines: bool,
) -> Result<SolveResult> {
    let mut r = SolveRequest::new(product, rate);
    r.assembler = assembler;
    r.belt = belt;
    r.inputs = inputs.to_vec();
    r.furnace = furnace.into();
    r.modules = modules.into();
    r.module_items = module_items.to_vec();
    r.beacons = beacons;
    r.surface = surface.map(|s| s.to_string());
    r.prefer_sa_machines = prefer_sa_machines;
    solve(&r, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::gamedata::bundled;
    #[test]
    fn gears_and_circuits() {
        let d = bundled();
        let r = calculate_production("electronic-circuit", 2.0, Assembler::Speed(0.75), 15.0, &[], "stone-furnace", &d, "none", &[], 0, None, false).unwrap();
        let s = r.step("electronic-circuit").unwrap();
        assert!((s.crafts_per_s - 2.0).abs() < 1e-6);
        assert!(r.step("copper-cable").is_some());
        assert!(r.raw_inputs.contains_key("iron-ore") || r.raw_inputs.contains_key("iron-plate"));
    }

    #[test]
    fn copt_cargo_reserves_joint_demand_for_shared_intermediates() {
        let data = bundled();
        let mut request = SolveRequest::new("cargo", 1.0);
        request.inputs = vec!["iron-plate".into(), "copper-plate".into()];
        let demands = IndexMap::from([
            ("electronic-circuit".into(), 0.001),
            ("copper-cable".into(), 0.0001),
        ]);
        let result = solve_cargo(&request, &demands, &data).unwrap();
        assert!((result.step("electronic-circuit").unwrap().crafts_per_s - 0.001).abs() < 1e-8);
        assert!((result.step("copper-cable").unwrap().outputs["copper-cable"] - 0.0031).abs() < 1e-8);
        assert!(result.byproducts.get("copper-cable").is_none());
        request.exclude_recipes.push("copper-cable".into());
        assert!(solve_cargo(&request, &demands, &data).is_err());
    }

    #[test]
    fn copt_bounded_oil_flows_require_cracking_or_explicit_consumers() {
        let data = bundled();
        let mut request = SolveRequest::new("cargo", 1.0);
        request.exclude_recipes = vec!["basic-oil-processing".into(), "coal-liquefaction".into()];
        // Require one concrete oil route so the test cannot silently fall back
        // to another refinery recipe if cracking is omitted.
        request.recipe_overrides.insert("heavy-oil".into(), "advanced-oil-processing".into());
        let demand = IndexMap::from([("petroleum-gas".into(), 10.0)]);
        let solution = solve_cargo(&request, &demand, &data).unwrap();
        assert!(solution.step("advanced-oil-processing").is_some());
        assert!(solution.step("heavy-oil-cracking").is_some());
        assert!(solution.step("light-oil-cracking").is_some());
        for item in ["heavy-oil", "light-oil", "petroleum-gas"] {
            let net = solution.steps.iter().map(|s| s.outputs.get(item).copied().unwrap_or(0.0)
                - s.inputs.get(item).copied().unwrap_or(0.0)).sum::<f64>();
            assert!((net - demand.get(item).copied().unwrap_or(0.0)).abs() < 1e-5, "{item}: {net}");
        }
        // Lubricant alone needs heavy oil but would strand petroleum gas.
        let unsupported = IndexMap::from([("lubricant".into(), 1.0)]);
        assert!(solve_cargo(&request, &unsupported, &data).is_err());
    }

    #[test]
    fn blue_science_ignores_offworld_inputs_of_unselected_recipes() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut request = SolveRequest::new("chemical-science-pack", 0.5);
        request.surface = Some("nauvis".into());
        request.exclude_recipes.push("coal-liquefaction".into());
        let result = solve_closed_oil(&request, &data).unwrap();
        assert!(!result.raw_inputs.contains_key("calcite"));
        assert!(!result.warnings.iter().any(|warning| warning.contains("calcite")));
    }

    #[test]
    fn vulcanus_carbon_uses_an_unlocked_chemical_plant() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut request = SolveRequest::new("carbon", 0.2);
        request.surface = Some("vulcanus".into());
        request.inputs = vec!["coal".into(), "sulfuric-acid".into()];
        request.recipe_overrides.insert("carbon".into(), "carbon".into());
        request.unlocked_machines = Some(HashSet::from(["chemical-plant".into()]));

        let result = solve(&request, &data).unwrap();

        assert_eq!(result.step("carbon").unwrap().machine, "chemical-plant");
    }

    #[test]
    fn existing_stone_supply_does_not_exclude_molten_copper() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut request = SolveRequest::new("metallurgic-science-pack", 0.1);
        request.surface = Some("vulcanus".into());
        request.inputs = ["stone", "calcite", "tungsten-plate", "tungsten-carbide"]
            .map(String::from).to_vec();
        request.recipe_overrides.insert("molten-copper".into(), "molten-copper-from-lava".into());

        let result = solve(&request, &data).unwrap();

        assert!(result.step("molten-copper-from-lava").is_some());
        assert!(!result.raw_inputs.contains_key("molten-copper"));
    }

    #[test]
    fn copt_scales_small_demands_and_reports_infeasibility() {
        let data = bundled();
        let mut request = SolveRequest::new("electronic-circuit", 3e-7);
        request.inputs = vec!["iron-plate".into(), "copper-plate".into()];
        let result = solve(&request, &data).unwrap();
        assert!((result.step("electronic-circuit").unwrap().crafts_per_s - 3e-7).abs() < 1e-12);
        request.exclude_recipes.push("copper-cable".into());
        assert!(solve(&request, &data).is_err());
    }

    #[test]
    fn highs_fallback_solves_equality_lp_and_reports_infeasibility() {
        // min x0 + 2·x1，约束 x0 + x1 = 3，x1 = 1 → x = (2, 1)
        let cols = vec![vec![(0, 1.0)], vec![(0, 1.0), (1, 1.0)]];
        let x = highs_eq(&[1.0, 2.0], &cols, &[3.0, 1.0]).unwrap();
        assert!((x[0] - 2.0).abs() < 1e-9 && (x[1] - 1.0).abs() < 1e-9);
        // x0 = -1 与 x0 ≥ 0 矛盾
        assert_eq!(highs_eq(&[1.0], &[vec![(0, 1.0)]], &[-1.0]).unwrap_err(), "约束不可行");
        assert!(is_model_status("约束不可行") && !is_model_status("COPT_CreateEnvWithConfig (-1): no license"));
    }

    #[test]
    fn sa_machine_recipes_avoid_self_bootstrap_and_pick_assembler() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut warnings = Vec::new();
        let cryo_recipe = &data.recipes["cryogenic-plant"];
        let m = machine_for(
            &data,
            cryo_recipe,
            "assembling-machine-3",
            "electric-furnace",
            &mut warnings,
            Some("aquilo"),
            true,
            true,
        )
        .unwrap();
        assert_eq!(
            m, "assembling-machine-3",
            "cryogenic-plant recipe must use assembler instead of self-bootstrapping in cryogenic-plant"
        );
        let pack_recipe = &data.recipes["cryogenic-science-pack"];
        let m_pack = machine_for(
            &data,
            pack_recipe,
            "assembling-machine-3",
            "electric-furnace",
            &mut warnings,
            Some("aquilo"),
            true,
            true,
        )
        .unwrap();
        assert_eq!(m_pack, "cryogenic-plant");
    }

    #[test]
    fn sa_machine_recipes_keep_baseline_selection_outside_aquilo() {
        let data = crate::rules::gamedata::bundled_space_age();
        let cases = [
            ("fulgora", "electromagnetic-plant", "electromagnetic-plant"),
            ("vulcanus", "foundry", "foundry"),
            ("gleba", "biochamber", "biochamber"),
            ("aquilo", "cryogenic-plant", "assembling-machine-3"),
            ("aquilo", "cryogenic-science-pack", "cryogenic-plant"),
        ];
        for (surface, recipe, expected) in cases {
            let mut warnings = Vec::new();
            let machine = machine_for(
                &data,
                &data.recipes[recipe],
                "assembling-machine-3",
                "electric-furnace",
                &mut warnings,
                Some(surface),
                true,
                true,
            )
            .unwrap();
            assert_eq!(machine, expected, "{recipe} on {surface}");
        }
    }
}
