//! L4 纯函数模块化子工厂拆分规划器（零 I/O，不读写游戏状态）。
//!
//! 基于 `geometry::solver::solve_cargo` 求解多产物平衡流率图，再按以下规则将其拆分为
//! 一组标准、可横向复制（`copies`）的自包含生产模块：
//! 1. 强耦合炼油与裂解步骤合并为单个 `oil-refining` 模块；
//! 2. 单一消费者本地中间品（如铜线→绿板）默认就地合并（`co_locate_single_consumer`），
//!    多消费者共享中间品自动独立为上游标准模块并通过显式 `ModuleLink` 声明接口；
//! 3. 每个模块按 `max_machines_per_module` 与 `max_belt_utilization` 自动推导最小横向复制份数 `copies`，
//!    确保单份模块的端口吞吐不超过单带上限、且 `copies * machines_per_copy >= machines_exact` 永不欠建；
//! 4. 输出每个标准模块的输入/输出端口契约、机器清单、功耗、估算占地与网格块数（对齐 `grid_unit`）。

use crate::core::utils::{fmt_g, py_round, Error, Result};
use crate::geometry::solver::{self, SolveRequest, Step, EPS};
use crate::rules::gamedata::{GameData, BEACON, BEACON_KW};
use indexmap::IndexMap;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

const OIL_RECIPES: [&str; 5] = [
    "advanced-oil-processing",
    "basic-oil-processing",
    "coal-liquefaction",
    "heavy-oil-cracking",
    "light-oil-cracking",
];
const MIN_BELT_UTILIZATION: f64 = 0.05;
const MAX_GOAL_RATE: f64 = 1_000_000.0;
const MAX_AUTO_COPIES: i64 = 10_000;
const MAX_MACHINES_PER_STEP: i64 = 100_000;

#[derive(Debug, Clone)]
pub struct ModularPlanRequest {
    pub goals: IndexMap<String, f64>,
    pub solve: SolveRequest,
    pub max_machines_per_module: i64,
    pub max_belt_utilization: f64,
    pub copies_override: Option<i64>,
    pub grid_unit: i64,
    pub co_locate_single_consumer: bool,
}

impl ModularPlanRequest {
    pub fn new(goals: IndexMap<String, f64>) -> Self {
        let (first_product, first_rate) = goals
            .iter()
            .next()
            .map(|(k, v)| (k.clone(), *v))
            .unwrap_or_else(|| ("iron-plate".into(), 1.0));
        Self {
            goals,
            solve: SolveRequest::new(&first_product, first_rate),
            max_machines_per_module: 12,
            max_belt_utilization: 0.95,
            copies_override: None,
            grid_unit: 32,
            co_locate_single_consumer: true,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.goals.is_empty() {
            return Err(Error::Value("modular_plan 至少需要一个目标产物与产率".into()));
        }
        for (item, rate) in &self.goals {
            if item.trim().is_empty() {
                return Err(Error::Value("modular_plan 目标产物名不能为空".into()));
            }
            if !rate.is_finite() || *rate <= 0.0 || *rate > MAX_GOAL_RATE {
                return Err(Error::Value(format!(
                    "modular_plan 目标 {item} 的产率必须在 (0, {MAX_GOAL_RATE}] 之间"
                )));
            }
        }
        if !(1..=256).contains(&self.max_machines_per_module) {
            return Err(Error::Value(
                "max_machines_per_module 必须在 1 到 256 之间".into(),
            ));
        }
        if !self.max_belt_utilization.is_finite()
            || self.max_belt_utilization < MIN_BELT_UTILIZATION
            || self.max_belt_utilization > 1.0
        {
            return Err(Error::Value(format!(
                "max_belt_utilization 必须在 [{MIN_BELT_UTILIZATION}, 1] 之间"
            )));
        }
        if !self.solve.belt.is_finite() || self.solve.belt < 1.0 || self.solve.belt > MAX_GOAL_RATE {
            return Err(Error::Value(format!(
                "belt_tier 必须在 [1, {MAX_GOAL_RATE}] 之间"
            )));
        }
        if let Some(c) = self.copies_override {
            if !(1..=256).contains(&c) {
                return Err(Error::Value("copies 必须在 1 到 256 之间".into()));
            }
        }
        if !(8..=128).contains(&self.grid_unit) {
            return Err(Error::Value("grid_unit 必须在 8 到 128 之间".into()));
        }
        self.solve.validate()
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ModulePort {
    pub item: String,
    pub kind: &'static str,
    pub rate_per_copy: f64,
    pub total_rate: f64,
    pub belts_per_copy: Option<i64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ModuleRecipeSpec {
    pub recipe: String,
    pub machine: String,
    pub machines_exact_per_copy: f64,
    pub machines_per_copy: i64,
    pub total_machines: i64,
    pub crafts_per_s_per_copy: f64,
    pub modules: Vec<String>,
    pub beacons: i64,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct Footprint {
    pub width: i64,
    pub height: i64,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct GridCells {
    pub cols: i64,
    pub rows: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ModuleBlock {
    pub id: String,
    pub name: String,
    pub role: &'static str,
    pub primary_output: String,
    pub copies: i64,
    pub recipes: Vec<ModuleRecipeSpec>,
    pub inputs: Vec<ModulePort>,
    pub outputs: Vec<ModulePort>,
    pub internal_flows: IndexMap<String, f64>,
    pub unit_machines: i64,
    pub total_machines: i64,
    pub unit_power_kw: f64,
    pub total_power_kw: f64,
    pub unit_footprint: Footprint,
    pub tiled_footprint: Footprint,
    pub grid_cells: GridCells,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ModuleLink {
    pub from_module: String,
    pub to_module: String,
    pub item: String,
    pub kind: &'static str,
    pub rate_per_s: f64,
    pub belts_needed: Option<i64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ModularPlanSummary {
    pub module_kinds: usize,
    pub total_instances: i64,
    pub total_machines: IndexMap<String, i64>,
    pub total_power_kw: f64,
    pub estimated_area_tiles: i64,
    pub grid_unit: i64,
    pub total_grid_cells: i64,
    pub belt_capacity: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ModularPlan {
    pub goals: IndexMap<String, f64>,
    pub external_inputs: IndexMap<String, f64>,
    pub byproducts: IndexMap<String, f64>,
    pub modules: Vec<ModuleBlock>,
    pub links: Vec<ModuleLink>,
    pub summary: ModularPlanSummary,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
struct Group {
    id: String,
    primary_output: String,
    role: &'static str,
    steps: Vec<Step>,
}

fn step_fuel_item(step: &Step, default_fuel: &str, data: &GameData) -> Option<String> {
    if step.fuel_per_s <= EPS {
        return None;
    }
    let mach = data.machine_of(&step.machine)?;
    if mach.fuel_categories.iter().any(|c| c == "nutrients") {
        Some("nutrients".into())
    } else if mach.fuel_categories.iter().any(|c| c == "food") {
        Some("bioflux".into())
    } else {
        Some(default_fuel.to_owned())
    }
}

impl Group {
    fn net_flows(
        &self,
        default_fuel: &str,
        data: &GameData,
    ) -> (IndexMap<String, f64>, IndexMap<String, f64>, IndexMap<String, f64>) {
        let mut prod: IndexMap<String, f64> = IndexMap::new();
        let mut cons: IndexMap<String, f64> = IndexMap::new();
        for s in &self.steps {
            for (k, &v) in &s.outputs {
                *prod.entry(k.clone()).or_insert(0.0) += v;
            }
            for (k, &v) in &s.inputs {
                *cons.entry(k.clone()).or_insert(0.0) += v;
            }
            if let Some(fuel_item) = step_fuel_item(s, default_fuel, data) {
                *cons.entry(fuel_item).or_insert(0.0) += s.fuel_per_s;
            }
        }
        let mut inputs = IndexMap::new();
        let mut outputs = IndexMap::new();
        let mut internal = IndexMap::new();
        let all_keys: BTreeSet<String> = prod.keys().chain(cons.keys()).cloned().collect();
        for k in all_keys {
            let p = prod.get(&k).copied().unwrap_or(0.0);
            let c = cons.get(&k).copied().unwrap_or(0.0);
            let matched = p.min(c);
            if matched > EPS {
                internal.insert(k.clone(), matched);
            }
            if c > p + EPS {
                inputs.insert(k.clone(), c - p);
            } else if p > c + EPS {
                outputs.insert(k.clone(), p - c);
            }
        }
        (inputs, outputs, internal)
    }

    fn total_machines_exact(&self) -> f64 {
        self.steps.iter().map(|s| s.machines_exact).sum()
    }
}

fn step_role(step: &Step, data: &GameData) -> &'static str {
    if OIL_RECIPES.contains(&step.recipe.as_str()) {
        return "refining";
    }
    if let Some(m) = data.machine_of(&step.machine) {
        if m.kind == "furnace" || step.machine == "foundry" {
            return "smelting";
        }
        if m.kind == "chemical-plant" || m.kind == "oil-refinery" {
            return "chemical";
        }
    }
    "production"
}

fn primary_output_of(step: &Step, goals: &IndexMap<String, f64>) -> String {
    if let Some(goal_hit) = step.outputs.keys().find(|k| goals.contains_key(*k)) {
        return goal_hit.clone();
    }
    step.outputs
        .iter()
        .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(k, _)| k.clone())
        .unwrap_or_else(|| step.recipe.clone())
}

fn can_co_locate(
    producer: &Group,
    consumer: &Group,
    goals: &IndexMap<String, f64>,
    external_inputs: &BTreeSet<String>,
    default_fuel: &str,
    data: &GameData,
    max_machines: i64,
) -> bool {
    if producer.role != "production" || consumer.role != "production" {
        return false;
    }
    if producer.steps.len() != 1 {
        return false;
    }
    if (producer.steps.len() + consumer.steps.len()) as i64 > max_machines {
        return false;
    }
    let (_, prod_out, _) = producer.net_flows(default_fuel, data);
    if prod_out.len() != 1 {
        return false;
    }
    let item = prod_out.keys().next().unwrap();
    if goals.contains_key(item) || external_inputs.contains(item) || data.is_fluid(item) {
        return false;
    }
    // Keep co-located groups compact when the consumer alone isn't already huge.
    let combined = producer.total_machines_exact() + consumer.total_machines_exact();
    let ratio = producer.total_machines_exact() / consumer.total_machines_exact().max(EPS);
    combined <= (max_machines as f64) * 4.0 || ratio <= 2.5
}

fn build_groups(
    steps: &[Step],
    goals: &IndexMap<String, f64>,
    external_inputs: &[String],
    default_fuel: &str,
    data: &GameData,
    co_locate: bool,
    max_machines: i64,
) -> Vec<Group> {
    let mut oil_steps = Vec::new();
    let mut groups = Vec::new();
    for step in steps {
        if OIL_RECIPES.contains(&step.recipe.as_str()) {
            oil_steps.push(step.clone());
        } else {
            let primary = primary_output_of(step, goals);
            let role = step_role(step, data);
            groups.push(Group {
                id: primary.clone(),
                primary_output: primary,
                role,
                steps: vec![step.clone()],
            });
        }
    }
    if !oil_steps.is_empty() {
        if (oil_steps.len() as i64) <= max_machines {
            let primary = oil_steps
                .iter()
                .flat_map(|s| s.outputs.keys())
                .find(|k| goals.contains_key(*k))
                .cloned()
                .unwrap_or_else(|| "petroleum-gas".into());
            groups.push(Group {
                id: "oil-refining".into(),
                primary_output: primary,
                role: "refining",
                steps: oil_steps,
            });
        } else {
            for step in oil_steps {
                let primary = primary_output_of(&step, goals);
                groups.push(Group {
                    id: step.recipe.clone(),
                    primary_output: primary,
                    role: "refining",
                    steps: vec![step],
                });
            }
        }
    }

    if co_locate {
        let ext_set: BTreeSet<String> = external_inputs.iter().cloned().collect();
        loop {
            let mut merged_any = false;
            let flows: Vec<_> = groups
                .iter()
                .map(|g| g.net_flows(default_fuel, data))
                .collect();
            let mut merge_pair: Option<(usize, usize)> = None;
            'outer: for i in 0..groups.len() {
                let (_, ref prod_out, _) = flows[i];
                if prod_out.len() != 1 {
                    continue;
                }
                let item = prod_out.keys().next().unwrap();
                let consumers: Vec<usize> = (0..groups.len())
                    .filter(|&j| j != i && flows[j].0.contains_key(item))
                    .collect();
                if consumers.len() == 1 {
                    let target = consumers[0];
                    if can_co_locate(
                        &groups[i],
                        &groups[target],
                        goals,
                        &ext_set,
                        default_fuel,
                        data,
                        max_machines,
                    ) {
                        merge_pair = Some((i, target));
                        break 'outer;
                    }
                }
            }
            if let Some((src, dst)) = merge_pair {
                let removed = groups.remove(src);
                let dst_idx = if src < dst { dst - 1 } else { dst };
                let mut combined_steps = removed.steps;
                combined_steps.extend(std::mem::take(&mut groups[dst_idx].steps));
                groups[dst_idx].steps = combined_steps;
                merged_any = true;
            }
            if !merged_any {
                break;
            }
        }
    }

    // Ensure unique module ids when multiple recipes share a primary output.
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for g in &mut groups {
        let count = seen.entry(g.id.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            g.id = format!("{}-{}", g.id, count);
        }
    }

    // Deterministic topological order: upstream producers before downstream consumers.
    let n = groups.len();
    let flows: Vec<_> = groups
        .iter()
        .map(|g| g.net_flows(default_fuel, data))
        .collect();
    let mut adj: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
    let mut indeg = vec![0usize; n];
    for i in 0..n {
        for out_item in flows[i].1.keys() {
            for j in 0..n {
                if i != j && flows[j].0.contains_key(out_item) && adj[i].insert(j) {
                    indeg[j] += 1;
                }
            }
        }
    }
    let mut ready: BTreeSet<(String, usize)> = (0..n)
        .filter(|&i| indeg[i] == 0)
        .map(|i| (groups[i].id.clone(), i))
        .collect();
    let mut order = Vec::with_capacity(n);
    while let Some((_, u)) = ready.pop_first() {
        order.push(u);
        for &v in &adj[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                ready.insert((groups[v].id.clone(), v));
            }
        }
    }
    // Append any residual nodes in case of a recipe cycle.
    if order.len() < n {
        let placed: BTreeSet<usize> = order.iter().copied().collect();
        let mut rest: Vec<usize> = (0..n).filter(|i| !placed.contains(i)).collect();
        rest.sort_by(|&a, &b| groups[a].id.cmp(&groups[b].id));
        order.extend(rest);
    }

    let mut indexed: Vec<Option<Group>> = groups.into_iter().map(Some).collect();
    order
        .into_iter()
        .map(|idx| indexed[idx].take().unwrap())
        .collect()
}

fn estimate_unit_footprint(recipes: &[ModuleRecipeSpec], data: &GameData) -> Footprint {
    let mut total_width = 0i64;
    let mut max_height = 0i64;
    for (idx, r) in recipes.iter().enumerate() {
        let (mw, mh) = data
            .machine_of(&r.machine)
            .map(|m| m.size)
            .unwrap_or((3, 3));
        let rows = if r.machines_per_copy >= 4 { 2 } else { 1 };
        let per_row = (r.machines_per_copy + rows - 1) / rows;
        let beacon_pad = if r.beacons > 0 { 4 } else { 0 };
        let stage_w = per_row * (mw + 1) + 2;
        let stage_h = rows * mh + (rows + 1) * 3 + beacon_pad;
        if idx > 0 {
            total_width += 2;
        }
        total_width += stage_w;
        max_height = max_height.max(stage_h);
    }
    Footprint {
        width: (total_width + 4).max(8),
        height: (max_height + 4).max(8),
    }
}

fn step_beacon_count(machines: i64, beacons: i64) -> i64 {
    if beacons > 0 {
        ((machines + 2) / 3) * beacons
    } else {
        0
    }
}

fn step_power_per_machine_kw(step: &Step, data: &GameData) -> f64 {
    if step.machines > 0 && step.power_kw > 0.0 {
        return step.power_kw / step.machines as f64;
    }
    let Some(mach) = data.machine_of(&step.machine) else {
        return 0.0;
    };
    let Some(pw) = mach.power_w.filter(|p| *p != 0.0) else {
        return 0.0;
    };
    let power_mult = data
        .effect(
            &step.modules,
            Some(&step.machine),
            Some(&step.recipe),
            &step.beacon_modules,
            None,
            step.beacons.max(0) as usize,
        )
        .map(|ef| ef.power_mult())
        .unwrap_or(1.0);
    pw * power_mult / 1000.0
}

fn checked_mul_i64(a: i64, b: i64) -> Result<i64> {
    a.checked_mul(b)
        .ok_or_else(|| Error::Value("modular_plan 计算规模超出安全整数范围".into()))
}

fn checked_add_i64(a: i64, b: i64) -> Result<i64> {
    a.checked_add(b)
        .ok_or_else(|| Error::Value("modular_plan 计算规模超出安全整数范围".into()))
}

fn bounded_ceil_copies(value: f64) -> Result<i64> {
    if !value.is_finite() || value < 0.0 {
        return Err(Error::Value("modular_plan 推导复制份数失败（数值无效）".into()));
    }
    let ceiled = value.ceil().max(1.0);
    if ceiled > MAX_AUTO_COPIES as f64 {
        Ok(MAX_AUTO_COPIES)
    } else {
        Ok(ceiled as i64)
    }
}

/// 将多产物目标拆解为一组可横向复制、带端口契约与占地估算的标准模块。
pub fn plan_modular_subfactory(req: &ModularPlanRequest, data: &GameData) -> Result<ModularPlan> {
    req.validate()?;
    let mut solve_req = req.solve.clone();
    if let Some((first_item, first_rate)) = req.goals.iter().next() {
        solve_req.product = first_item.clone();
        solve_req.rate = *first_rate;
    }
    let solved = solver::solve_cargo(&solve_req, &req.goals, data)?;
    let belt_cap = solve_req.belt.max(EPS);
    let max_port_rate = (belt_cap * req.max_belt_utilization).max(EPS);

    let groups = build_groups(
        &solved.steps,
        &req.goals,
        &solve_req.inputs,
        &solve_req.fuel,
        data,
        req.co_locate_single_consumer,
        req.max_machines_per_module,
    );

    let mut modules = Vec::with_capacity(groups.len());
    // Drop monolithic pre-split belt overflow warnings from solve_cargo; post-split
    // per-module port checks below emit accurate belt warnings if any copy still overflows.
    let stale_belt_warnings: BTreeSet<String> = solved
        .belts
        .iter()
        .filter(|b| b.over && !b.advice.is_empty())
        .map(|b| format!("{}: {}", b.item, b.advice))
        .collect();
    let mut warnings: Vec<String> = solved
        .warnings
        .iter()
        .filter(|w| !stale_belt_warnings.contains(*w))
        .cloned()
        .collect();
    let mut total_machines: IndexMap<String, i64> = IndexMap::new();
    let mut total_power_kw = 0.0;
    let mut estimated_area_tiles = 0i64;
    let mut total_instances = 0i64;
    let mut total_grid_cells = 0i64;

    for (idx, g) in groups.iter().enumerate() {
        let (in_map, out_map, internal_flows) = g.net_flows(&solve_req.fuel, data);
        let copies = if let Some(forced) = req.copies_override {
            forced
        } else {
            let by_machines =
                bounded_ceil_copies(g.total_machines_exact() / req.max_machines_per_module as f64)?;
            let mut by_belt = 1i64;
            for (item, &rate) in in_map.iter().chain(out_map.iter()) {
                if data.is_fluid(item) {
                    continue;
                }
                let needed = bounded_ceil_copies((rate / max_port_rate) - 1e-9)?;
                by_belt = by_belt.max(needed);
            }
            let mut c = by_machines.max(by_belt).max(1);
            // If per-copy integer rounding still exceeds max_machines_per_module and splitting helps,
            // increase copies until within budget (capped at MAX_AUTO_COPIES).
            let min_possible = g.steps.len() as i64;
            if min_possible <= req.max_machines_per_module {
                while c < MAX_AUTO_COPIES {
                    let mut rounded_sum = 0i64;
                    let mut overflowed = false;
                    for s in &g.steps {
                        let exact = (s.machines_exact / c as f64) - 1e-7;
                        if !exact.is_finite() || exact > MAX_MACHINES_PER_STEP as f64 {
                            overflowed = true;
                            break;
                        }
                        rounded_sum = rounded_sum.saturating_add(1.max(exact.ceil() as i64));
                    }
                    if !overflowed && rounded_sum <= req.max_machines_per_module {
                        break;
                    }
                    c += 1;
                }
            }
            c
        };

        let mod_id = format!("mod-{:02}-{}", idx + 1, g.id);
        let mut recipes = Vec::with_capacity(g.steps.len());
        let mut unit_machines = 0i64;
        let mut unit_power = 0.0;
        for s in &g.steps {
            let exact_per_copy = s.machines_exact / copies as f64;
            if !exact_per_copy.is_finite()
                || exact_per_copy < 0.0
                || exact_per_copy > MAX_MACHINES_PER_STEP as f64
            {
                return Err(Error::Value(format!(
                    "模块 {mod_id} 配方 {} 所需机器数超出安全规划范围",
                    s.recipe
                )));
            }
            let per_copy = 1.max((exact_per_copy - 1e-7).ceil() as i64);
            let step_total = checked_mul_i64(per_copy, copies)?;
            let unit_beacons = step_beacon_count(per_copy, s.beacons);
            let total_beacons = checked_mul_i64(unit_beacons, copies)?;
            let per_machine_kw = step_power_per_machine_kw(s, data);
            let step_unit_power =
                per_machine_kw * per_copy as f64 + unit_beacons as f64 * BEACON_KW;
            unit_machines = checked_add_i64(unit_machines, per_copy)?;
            unit_power += step_unit_power;
            let entry = total_machines.entry(s.machine.clone()).or_insert(0);
            *entry = checked_add_i64(*entry, step_total)?;
            if total_beacons > 0 {
                let beacon_entry = total_machines.entry(BEACON.into()).or_insert(0);
                *beacon_entry = checked_add_i64(*beacon_entry, total_beacons)?;
            }
            recipes.push(ModuleRecipeSpec {
                recipe: s.recipe.clone(),
                machine: s.machine.clone(),
                machines_exact_per_copy: py_round(exact_per_copy, 4),
                machines_per_copy: per_copy,
                total_machines: step_total,
                crafts_per_s_per_copy: py_round(s.crafts_per_s / copies as f64, 4),
                modules: s.modules.clone(),
                beacons: s.beacons,
            });
        }
        if req.copies_override.is_none() && unit_machines > req.max_machines_per_module {
            warnings.push(format!(
                "模块 {mod_id} 单份机器数 {unit_machines} 超出 max_machines_per_module={}（复制份数={copies}）",
                req.max_machines_per_module
            ));
        }

        let make_ports = |map: &IndexMap<String, f64>, warnings: &mut Vec<String>, mod_id: &str| {
            map.iter()
                .map(|(item, &total_rate)| {
                    let fluid = data.is_fluid(item);
                    let rate_per_copy = total_rate / copies as f64;
                    let belts_per_copy = (!fluid).then(|| {
                        1.max(((rate_per_copy / belt_cap) - 1e-9).ceil() as i64)
                    });
                    if let Some(b) = belts_per_copy {
                        if b > 1 {
                            warnings.push(format!(
                                "模块 {mod_id} 的端口 {item} 单份需求 {}/s 超过单条传送带上限 {}/s，需要 {b} 条带或升级传送带",
                                fmt_g(rate_per_copy, 4),
                                fmt_g(belt_cap, 4)
                            ));
                        }
                    }
                    ModulePort {
                        item: item.clone(),
                        kind: if fluid { "fluid" } else { "item" },
                        rate_per_copy: py_round(rate_per_copy, 4),
                        total_rate: py_round(total_rate, 4),
                        belts_per_copy,
                    }
                })
                .collect::<Vec<_>>()
        };

        let inputs = make_ports(&in_map, &mut warnings, &mod_id);
        let outputs = make_ports(&out_map, &mut warnings, &mod_id);
        let unit_footprint = estimate_unit_footprint(&recipes, data);
        let tiled_width = checked_add_i64(
            checked_mul_i64(unit_footprint.width, copies)?,
            checked_mul_i64(2, copies - 1)?,
        )?;
        let tiled_footprint = Footprint {
            width: tiled_width,
            height: unit_footprint.height,
        };
        let grid_cells = GridCells {
            cols: (unit_footprint.width + req.grid_unit - 1) / req.grid_unit,
            rows: (unit_footprint.height + req.grid_unit - 1) / req.grid_unit,
        };
        let mod_total_power = unit_power * copies as f64;
        let mod_total_machines = checked_mul_i64(unit_machines, copies)?;
        let mod_area = checked_mul_i64(tiled_footprint.width, tiled_footprint.height)?;
        let mod_grid_cells = checked_mul_i64(
            checked_mul_i64(grid_cells.cols, grid_cells.rows)?,
            copies,
        )?;
        total_power_kw += mod_total_power;
        estimated_area_tiles = checked_add_i64(estimated_area_tiles, mod_area)?;
        total_instances = checked_add_i64(total_instances, copies)?;
        total_grid_cells = checked_add_i64(total_grid_cells, mod_grid_cells)?;

        modules.push(ModuleBlock {
            id: mod_id,
            name: g.id.clone(),
            role: g.role,
            primary_output: g.primary_output.clone(),
            copies,
            recipes,
            inputs,
            outputs,
            internal_flows: internal_flows
                .into_iter()
                .map(|(k, v)| (k, py_round(v, 4)))
                .collect(),
            unit_machines,
            total_machines: mod_total_machines,
            unit_power_kw: py_round(unit_power, 1),
            total_power_kw: py_round(mod_total_power, 1),
            unit_footprint,
            tiled_footprint,
            grid_cells,
        });
    }

    let mut external_raw = solved.raw_inputs;
    for (fuel_item, fuel_rate) in solved.fuel {
        if fuel_rate > EPS {
            *external_raw.entry(fuel_item).or_insert(0.0) += fuel_rate;
        }
    }

    // Build explicit inter-module logistics links, deducting external/imported supply
    // so emitted producer links never overstate module output.
    let mut producers_by_item: BTreeMap<String, Vec<(String, f64)>> = BTreeMap::new();
    let mut consumers_by_item: BTreeMap<String, f64> = BTreeMap::new();
    for m in &modules {
        for out in &m.outputs {
            producers_by_item
                .entry(out.item.clone())
                .or_default()
                .push((m.id.clone(), out.total_rate));
        }
        for inp in &m.inputs {
            *consumers_by_item.entry(inp.item.clone()).or_insert(0.0) += inp.total_rate;
        }
    }
    let mut links = Vec::new();
    for consumer in &modules {
        for inp in &consumer.inputs {
            let Some(producers) = producers_by_item.get(&inp.item) else {
                continue;
            };
            let prod_sum: f64 = producers.iter().map(|(_, r)| *r).sum();
            let cons_sum = consumers_by_item.get(&inp.item).copied().unwrap_or(0.0);
            if prod_sum <= EPS || cons_sum <= EPS {
                continue;
            }
            let imported = external_raw.get(&inp.item).copied().unwrap_or(0.0);
            let module_supplied_total = (cons_sum - imported).max(0.0).min(prod_sum);
            if module_supplied_total <= EPS {
                continue;
            }
            let consumer_from_modules = inp.total_rate * (module_supplied_total / cons_sum);
            for (from_id, from_rate) in producers {
                if from_id == &consumer.id {
                    continue;
                }
                let share = consumer_from_modules * (*from_rate / prod_sum);
                if share <= EPS {
                    continue;
                }
                let fluid = data.is_fluid(&inp.item);
                let belts_needed =
                    (!fluid).then(|| 1.max(((share / belt_cap) - 1e-9).ceil() as i64));
                links.push(ModuleLink {
                    from_module: from_id.clone(),
                    to_module: consumer.id.clone(),
                    item: inp.item.clone(),
                    kind: if fluid { "fluid" } else { "item" },
                    rate_per_s: py_round(share, 4),
                    belts_needed,
                });
            }
        }
    }

    let external_inputs = external_raw
        .into_iter()
        .map(|(k, v)| (k, py_round(v, 4)))
        .collect();
    let byproducts = solved
        .byproducts
        .into_iter()
        .map(|(k, v)| (k, py_round(v, 4)))
        .collect();
    let unique_warnings: BTreeSet<String> = warnings.into_iter().collect();

    Ok(ModularPlan {
        goals: req
            .goals
            .iter()
            .map(|(k, &v)| (k.clone(), py_round(v, 4)))
            .collect(),
        external_inputs,
        byproducts,
        summary: ModularPlanSummary {
            module_kinds: modules.len(),
            total_instances,
            total_machines,
            total_power_kw: py_round(total_power_kw, 1),
            estimated_area_tiles,
            grid_unit: req.grid_unit,
            total_grid_cells,
            belt_capacity: belt_cap,
        },
        modules,
        links,
        warnings: unique_warnings.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::solver::Assembler;
    use crate::rules::gamedata::{bundled, bundled_space_age};

    #[test]
    fn co_locates_copper_cable_inside_electronic_circuit_module() {
        let data = bundled();
        let mut req = ModularPlanRequest::new(IndexMap::from([("electronic-circuit".into(), 6.0)]));
        req.solve.assembler = Assembler::Name("assembling-machine-2".into());
        req.solve.inputs = vec!["iron-plate".into(), "copper-plate".into()];
        let plan = plan_modular_subfactory(&req, &data).unwrap();

        assert_eq!(plan.modules.len(), 1);
        let m = &plan.modules[0];
        assert_eq!(m.primary_output, "electronic-circuit");
        assert!(m.recipes.iter().any(|r| r.recipe == "copper-cable"));
        assert!(m.recipes.iter().any(|r| r.recipe == "electronic-circuit"));
        assert!(m.internal_flows.contains_key("copper-cable"));
        assert!(
            !m.inputs.iter().any(|p| p.item == "copper-cable"),
            "co-located copper-cable should not leak as an external module input"
        );
        assert_eq!(plan.links.len(), 0);
        assert!((plan.external_inputs["iron-plate"] - 6.0).abs() < 1e-3);
        assert!((plan.external_inputs["copper-plate"] - 9.0).abs() < 1e-3);
    }

    #[test]
    fn replicates_module_horizontally_when_rate_exceeds_belt_or_machine_budget() {
        let data = bundled();
        let mut req =
            ModularPlanRequest::new(IndexMap::from([("electronic-circuit".into(), 30.0)]));
        req.solve.assembler = Assembler::Name("assembling-machine-2".into());
        req.solve.belt = 15.0;
        req.solve.inputs = vec!["iron-plate".into(), "copper-plate".into()];
        req.max_machines_per_module = 10;
        req.max_belt_utilization = 0.95;

        let plan = plan_modular_subfactory(&req, &data).unwrap();
        assert_eq!(plan.modules.len(), 1);
        let m = &plan.modules[0];
        // 30/s copper-plate need = 45/s -> requires at least 4 copies for <= 14.25/s per port,
        // and total machines are 50 -> >= 5 copies for <= 10 machines/copy.
        assert!(m.copies >= 5, "expected copies >= 5, got {}", m.copies);
        assert!(
            m.unit_machines <= req.max_machines_per_module,
            "unit machines {} exceeded cap {}",
            m.unit_machines,
            req.max_machines_per_module
        );
        for port in m.inputs.iter().chain(m.outputs.iter()) {
            if port.kind == "item" {
                assert!(
                    port.rate_per_copy <= 15.0 * 0.95 + 1e-4,
                    "port {} rate_per_copy {} exceeded belt budget",
                    port.item,
                    port.rate_per_copy
                );
                assert_eq!(port.belts_per_copy, Some(1));
            }
        }
        // Verify zero undersizing across all copies.
        for r in &m.recipes {
            assert!(
                (r.total_machines as f64) + 1e-6 >= r.machines_exact_per_copy * m.copies as f64
            );
        }
        // Monolithic pre-split belt overflow warnings must not leak once each copy fits on one belt.
        assert!(
            plan.warnings.is_empty(),
            "stale pre-split belt warnings leaked after splitting: {:?}",
            plan.warnings
        );

        // When copies is forced to 1, post-split port overflow warnings are still emitted.
        req.copies_override = Some(1);
        let unsplit = plan_modular_subfactory(&req, &data).unwrap();
        assert!(
            unsplit
                .warnings
                .iter()
                .any(|w| w.contains("copper-plate") && w.contains("超过单条传送带上限")),
            "expected post-split belt warning when copies=1, got: {:?}",
            unsplit.warnings
        );
    }

    #[test]
    fn computes_power_from_rounded_up_machines_and_preserves_non_belt_warnings() {
        let data = bundled();
        // 3.6/s electronic-circuit in assembling-machine-2 (150 kW each):
        // exact = 2.4 circuit + 3.6 cable; with copies=2 -> per_copy = ceil(1.2)=2 + ceil(1.8)=2 = 4/copy (8 total).
        let mut req = ModularPlanRequest::new(IndexMap::from([("electronic-circuit".into(), 3.6)]));
        req.solve.assembler = Assembler::Name("assembling-machine-2".into());
        req.solve.inputs = vec!["iron-plate".into(), "copper-plate".into()];
        req.copies_override = Some(2);

        let plan = plan_modular_subfactory(&req, &data).unwrap();
        let m = &plan.modules[0];
        let machine_kw = data.machine_of("assembling-machine-2").unwrap().power_w.unwrap() / 1000.0;
        assert_eq!(m.unit_machines, 4);
        assert_eq!(m.total_machines, 8);
        assert!(
            (m.unit_power_kw - machine_kw * 4.0).abs() < 1e-3,
            "expected unit_power_kw={} for 4 rounded machines, got {}",
            machine_kw * 4.0,
            m.unit_power_kw
        );
        assert!(
            (m.total_power_kw - machine_kw * 8.0).abs() < 1e-3,
            "expected total_power_kw={} for 8 rounded machines, got {}",
            machine_kw * 8.0,
            m.total_power_kw
        );
        assert!((plan.summary.total_power_kw - m.total_power_kw).abs() < 1e-3);

        // Non-belt solver warnings (e.g. fluid recipe upgrading assembling-machine-1) must be preserved.
        let mut fluid_req =
            ModularPlanRequest::new(IndexMap::from([("processing-unit".into(), 0.2)]));
        fluid_req.solve.assembler = Assembler::Name("assembling-machine-1".into());
        fluid_req.solve.inputs = vec![
            "electronic-circuit".into(),
            "advanced-circuit".into(),
            "sulfuric-acid".into(),
        ];
        let fluid_plan = plan_modular_subfactory(&fluid_req, &data).unwrap();
        assert!(
            fluid_plan.warnings.iter().any(|w| w.contains("需要流体")),
            "expected fluid assembler upgrade warning to be preserved, got: {:?}",
            fluid_plan.warnings
        );
    }

    #[test]
    fn multi_product_science_extracts_shared_intermediates_and_links_in_topo_order() {
        let data = bundled();
        let mut req = ModularPlanRequest::new(IndexMap::from([
            ("automation-science-pack".into(), 1.0),
            ("logistic-science-pack".into(), 1.0),
        ]));
        req.solve.assembler = Assembler::Name("assembling-machine-2".into());
        req.solve.inputs = vec!["iron-plate".into(), "copper-plate".into()];

        let plan = plan_modular_subfactory(&req, &data).unwrap();
        // iron-gear-wheel is consumed by automation-science-pack, transport-belt, and inserter -> must be shared module.
        let gear_idx = plan
            .modules
            .iter()
            .position(|m| m.primary_output == "iron-gear-wheel")
            .expect("shared iron-gear-wheel should be its own module");
        let red_idx = plan
            .modules
            .iter()
            .position(|m| m.primary_output == "automation-science-pack")
            .expect("red science module present");
        let green_idx = plan
            .modules
            .iter()
            .position(|m| m.primary_output == "logistic-science-pack")
            .expect("green science module present");

        assert!(gear_idx < red_idx, "upstream gears must precede red science");
        assert!(
            plan.links
                .iter()
                .any(|l| l.from_module == plan.modules[gear_idx].id
                    && l.to_module == plan.modules[red_idx].id
                    && l.item == "iron-gear-wheel"),
            "expected explicit ModuleLink from gears to red science"
        );
        assert!(
            plan.links
                .iter()
                .any(|l| l.to_module == plan.modules[green_idx].id),
            "expected explicit ModuleLink into green science"
        );
        assert!(plan.summary.total_instances >= plan.modules.len() as i64);
        assert!(plan.summary.total_power_kw > 0.0);
        assert!(plan.summary.estimated_area_tiles > 0);
    }

    #[test]
    fn groups_oil_refining_and_cracking_into_single_refining_module() {
        let data = bundled();
        let mut req = ModularPlanRequest::new(IndexMap::from([("petroleum-gas".into(), 10.0)]));
        req.solve.exclude_recipes = vec!["basic-oil-processing".into(), "coal-liquefaction".into()];
        req.solve
            .recipe_overrides
            .insert("heavy-oil".into(), "advanced-oil-processing".into());

        let plan = plan_modular_subfactory(&req, &data).unwrap();
        let oil = plan
            .modules
            .iter()
            .find(|m| m.role == "refining")
            .expect("expected cohesive oil-refining module");
        assert_eq!(oil.name, "oil-refining");
        assert!(oil.recipes.iter().any(|r| r.recipe == "advanced-oil-processing"));
        assert!(oil.recipes.iter().any(|r| r.recipe == "heavy-oil-cracking"));
        assert!(oil.recipes.iter().any(|r| r.recipe == "light-oil-cracking"));
        assert!(oil.outputs.iter().any(|p| p.item == "petroleum-gas" && p.kind == "fluid"));
    }

    #[test]
    fn supports_space_age_surface_planning_and_validation() {
        let data = bundled_space_age();
        let mut req = ModularPlanRequest::new(IndexMap::from([("carbon".into(), 2.0)]));
        req.solve.surface = Some("vulcanus".into());
        req.solve.inputs = vec!["coal".into(), "sulfuric-acid".into()];
        req.solve
            .recipe_overrides
            .insert("carbon".into(), "carbon".into());
        req.copies_override = Some(2);

        let plan = plan_modular_subfactory(&req, &data).unwrap();
        assert_eq!(plan.modules.len(), 1);
        assert_eq!(plan.modules[0].copies, 2);

        // Validation checks
        assert!(plan_modular_subfactory(&ModularPlanRequest::new(IndexMap::new()), &data).is_err());
        let mut bad = ModularPlanRequest::new(IndexMap::from([("iron-plate".into(), 0.0)]));
        assert!(plan_modular_subfactory(&bad, &data).is_err());
        bad.goals.insert("iron-plate".into(), 1.0);
        bad.max_belt_utilization = 1.5;
        assert!(plan_modular_subfactory(&bad, &data).is_err());
        bad.max_belt_utilization = 1e-300;
        assert!(plan_modular_subfactory(&bad, &data).is_err());
        bad.max_belt_utilization = 0.9;
        bad.goals.insert("iron-plate".into(), 1e12);
        assert!(plan_modular_subfactory(&bad, &data).is_err());
        bad.goals.insert("iron-plate".into(), 1.0);
        bad.grid_unit = 4;
        assert!(plan_modular_subfactory(&bad, &data).is_err());
    }

    #[test]
    fn includes_burner_fuel_and_respects_small_machine_cap() {
        let data = bundled();
        let mut req = ModularPlanRequest::new(IndexMap::from([("iron-plate".into(), 4.0)]));
        req.solve.furnace = "stone-furnace".into();
        let plan = plan_modular_subfactory(&req, &data).unwrap();
        assert!(
            plan.external_inputs.get("coal").copied().unwrap_or(0.0) > 0.0,
            "burner smelting must include coal in external_inputs: {:?}",
            plan.external_inputs
        );
        let smelt = &plan.modules[0];
        assert!(
            smelt.inputs.iter().any(|p| p.item == "coal" && p.total_rate > 0.0),
            "burner smelting module must declare a coal input port: {:?}",
            smelt.inputs
        );
        assert!(
            smelt.unit_power_kw > 0.0 && plan.summary.total_power_kw > 0.0,
            "burner machines should report non-zero thermal power"
        );

        // When max_machines_per_module=1, co-location and oil grouping split so every module respects the cap.
        let mut tiny = ModularPlanRequest::new(IndexMap::from([("electronic-circuit".into(), 1.0)]));
        tiny.solve.assembler = Assembler::Name("assembling-machine-2".into());
        tiny.solve.inputs = vec!["iron-plate".into(), "copper-plate".into()];
        tiny.max_machines_per_module = 1;
        let tiny_plan = plan_modular_subfactory(&tiny, &data).unwrap();
        assert_eq!(tiny_plan.modules.len(), 2);
        assert!(tiny_plan.modules.iter().all(|m| m.unit_machines <= 1));
    }
}
