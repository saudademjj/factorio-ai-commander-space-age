//! 只调整母星新油井的候选，不改变已建管口或跨区接入权限。
use super::*;

// 同等需求下，用需要几条独立干管近似拆分油田的代价。
pub(crate) fn field_cost(distance: f64, capacity: f64, remaining: f64) -> f64 {
    distance * (remaining / capacity.max(0.01)).ceil().max(1.)
}

type Well = (i64, i64, f64);
fn rank(ws: &mut Vec<Well>, target: Tile, remaining: f64) {
    let mut groups = group_wells_by_proximity(ws, 64);
    groups.sort_by(|a, b| {
        let cost = |g: &[Well]| {
            let cap = g
                .iter()
                .map(|v| 2f64.max(v.2 * WELL_RATE / WELL_FULL))
                .sum();
            field_cost(dist_i((g[0].0, g[0].1), target), cap, remaining)
        };
        cost(a).total_cmp(&cost(b))
    });
    *ws = groups.into_iter().flatten().collect()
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

    pub(super) fn survey(&self, target: Tile) -> Result<Vec<Well>> {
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

    pub(super) fn prioritize(&self, ws: &mut Vec<Well>, target: Tile, remaining: f64) {
        rank(ws, target, remaining);
        eprintln!(
            "原油口 {target:?} 待供含余量 {remaining:.2}/s，可选 {} 口，首选 {:?}",
            ws.len(),
            ws.first()
        );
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
        let mut wells = vec![(110, 0, 300000.), (190, 0, 600000.), (205, 0, 600000.)];
        rank(&mut wells, (0, 0), 9.);
        assert_eq!(wells[0].0, 110);
        rank(&mut wells, (0, 0), 32.);
        assert_eq!(wells[0].0, 190);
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
