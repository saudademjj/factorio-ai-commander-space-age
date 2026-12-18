//! 只调整母星新油井的候选，不改变已建管口或跨区接入权限。
use super::*;

type Well = (i64, i64, f64);
type Pump = (Entity, Tile, f64);

// Try every field as the first trunk. Charge each additional branch to the same tree.
pub(crate) fn field_order(
    groups: &[Vec<(Tile, f64)>],
    target: Tile,
    need: f64,
    pending: f64,
) -> Vec<usize> {
    let enough = |g: &Vec<(Tile, f64)>, rate| g.iter().map(|w| w.1).sum::<f64>() + 1e-9 >= rate;
    let budget = if groups.iter().any(|g| enough(g, pending)) {
        pending
    } else {
        need
    };
    let single = groups.iter().any(|g| enough(g, budget));
    let mut best = None;
    for (start, g) in groups.iter().enumerate() {
        if g.is_empty() || single && !enough(g, budget) {
            continue;
        }
        let mut points = vec![target];
        let mut demand = budget;
        let mut order = vec![];
        let mut length = 0;
        while demand > 1e-9 {
            let next = groups
                .iter()
                .enumerate()
                .filter(|(j, g)| {
                    !g.is_empty() && !order.contains(j) && (!order.is_empty() || *j == start)
                })
                .map(|(j, g)| {
                    let mut tree = points.clone();
                    let mut left = demand;
                    for &(tile, rate) in g {
                        if rate <= 0. {
                            continue;
                        }
                        tree.push(tile);
                        left -= rate;
                        if left <= 1e-9 {
                            break;
                        }
                    }
                    (crate::geometry::rectilinear_tree(&tree), j, tree, left)
                })
                .min_by_key(|v| v.0);
            let Some((cost, j, tree, left)) = next else {
                break;
            };
            length = cost;
            order.push(j);
            points = tree;
            demand = left;
        }
        let key = (length, order.len());
        if best.as_ref().is_none_or(|(k, _)| key < *k) {
            best = Some((key, order));
        }
    }
    best.map(|(_, order)| order).unwrap_or_default()
}

pub(super) fn select(
    groups: Vec<Vec<Pump>>,
    target: Tile,
    need: f64,
    remaining: f64,
) -> (Vec<Pump>, f64) {
    let ports: Vec<_> = groups
        .iter()
        .map(|g| g.iter().map(|p| (p.1, p.2)).collect())
        .collect();
    let order = field_order(&ports, target, need, remaining);
    let mut chosen = vec![];
    let mut total = 0.;
    for &j in &order {
        for p in &groups[j] {
            chosen.push(p.clone());
            total += p.2;
            if total + 1e-9 >= need {
                break;
            }
        }
        if total + 1e-9 >= need {
            break;
        }
    }
    if order.len() > 1 {
        let mut points = vec![target];
        points.extend(chosen.iter().map(|p| p.1));
        eprintln!(
            "原油口 {target:?} 单个可建井群不足 {need:.2}/s，合并 {} 群，含连接管估长 {} 格",
            order.len(),
            crate::geometry::rectilinear_tree(&points)
        );
    }
    (chosen, total)
}

fn pending<'a>(plans: impl Iterator<Item = &'a crate::world::PlanRecord>) -> f64 {
    plans
        .filter(|p| !matches!(p.status.as_str(), "abandoned" | "done" | "cancelled"))
        .flat_map(|p| &p.plan.steps)
        .filter(|s| {
            s.kind == "fluid"
                && s.status != "done"
                && (s.id.contains(CRUDE)
                    || s.params
                        .get("ports")
                        .is_some_and(|v| lua_list(v).iter().any(|p| p == "in:crude-oil")))
        })
        .map(|s| s.rate)
        .sum()
}

impl FluidSupplier<'_> {
    pub(super) fn demand(&self, need: f64) -> f64 {
        let unmet = self
            .c
            .with_snap(|s| pending(s.plans.values()))
            .unwrap_or_default();
        need.max(unmet * MARGIN)
    }

    pub(crate) fn survey(&self, target: Tile) -> Result<Vec<Well>> {
        // 先生成再扫描，避免旧的空簇缓存掩盖新生成的井。
        let (x, y) = target;
        if self.c.ensure_chunks(x - 768, y - 768, x + 768, y + 768) > 0 {
            self.sup.clear_caches()
        }
        let mut list = self.collect_wells(target, CRUDE, true)?;
        let occupied = self
            .c
            .with_snap(|s| {
                s.assets
                    .assets
                    .values()
                    .filter(|e| e.name == "pumpjack")
                    .map(|e| (e.x + 1, e.y + 1))
                    .collect::<HashSet<_>>()
            })
            .unwrap_or_default();
        list.retain(|&(x, y, _)| !occupied.contains(&(x, y)));
        Ok(list)
    }
}

// 2.1.24 core/prototypes/utility-constants.lua 为 320，按项目的 300 格设计限值留余量。
pub(super) fn added_extent(before: &FluidReport, after: &FluidReport) -> Vec<String> {
    after
        .issues
        .iter()
        .filter(|i| {
            i.kind == "fluid_extent"
                && !before
                    .issues
                    .iter()
                    .any(|b| b.kind == i.kind && b.at == i.at && b.detail == i.detail)
        })
        .map(|i| i.detail.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn well_budget_uses_open_requests_only() {
        let mut p = crate::world::Plan::new("p1", "plastic-bar", 1.);
        for status in ["done", "pending", "pending"] {
            let mut s = crate::world::PlanStep::new("s1-fluid-crude-oil", "fluid", "原油");
            s.status = status.into();
            s.rate = 12.;
            p.steps.push(s)
        }
        let mut row = crate::world::PlanRecord {
            plan_id: "p1".into(),
            product: "plastic-bar".into(),
            status: "running".into(),
            rate: 1.,
            plan: p,
            pending_hooks: vec![],
        };
        assert_eq!(pending([&row].into_iter()), 24.);
        row.status = "abandoned".into();
        assert_eq!(pending([&row].into_iter()), 0.);
    }
    #[test]
    fn well_budget_can_prefer_a_shared_field() {
        let groups = vec![
            vec![((110, 0), 10.)],
            vec![((190, 0), 20.), ((205, 0), 20.)],
        ];
        assert_eq!(field_order(&groups, (0, 0), 9., 9.), [0]);
        assert_eq!(field_order(&groups, (0, 0), 9., 32.), [1]);
        let actual = vec![vec![((-190, -194), 9.)], vec![((-720, -239), 32.)]];
        assert_eq!(field_order(&actual, (-290, -200), 30., 50.), [1]);
    }
    #[test]
    fn well_budget_counts_branches_and_interfield_links() {
        let groups = vec![vec![((10, 0), 5.), ((10, 60), 5.)], vec![((40, 0), 10.)]];
        assert_eq!(field_order(&groups, (0, 0), 10., 10.), [1]);
        let groups = vec![
            vec![((-40, 0), 5.)],
            vec![((60, 0), 5.)],
            vec![((130, 0), 5.)],
        ];
        let picked = field_order(&groups, (0, 0), 10., 10.);
        assert_eq!(picked.len(), 2);
        assert!(picked.contains(&0) && picked.contains(&1));
    }
    #[test]
    fn well_budget_checks_the_joined_network() {
        let data = crate::rules::gamedata::bundled_space_age();
        let pipes: Vec<_> = (0..330)
            .map(|x| Entity::new("pipe", x, 0, 1, 1, N))
            .collect();
        let report = |es: &[Entity]| check_fluids(es, &data, false);
        assert_eq!(crate::geometry::templates::fluids::EXTENT_MAX, 300);
        assert!(added_extent(&report(&pipes[..250]), &report(&pipes[..300])).is_empty());
        assert!(!added_extent(&report(&pipes[..250]), &report(&pipes[..301])).is_empty());
        assert!(!added_extent(&report(&pipes[..301]), &report(&pipes)).is_empty());
        assert!(added_extent(&report(&pipes), &report(&pipes)).is_empty());
    }
}
