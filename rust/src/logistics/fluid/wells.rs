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

#[derive(Default)]
pub(super) struct WellPolicy {
    field: Option<Tile>,
    members: HashSet<Tile>,
    blocked: Vec<crate::core::BoxI>,
}
impl WellPolicy {
    fn from_snapshot(s: &crate::world::WorldSnapshot, id: &str) -> Self {
        use crate::logistics::reserve;
        let mut blocked = reserve::leases(s, Some(id));
        blocked.extend(reserve::pending(s, Some(id)));
        let plan = s.district_data.get(reserve::PLAN);
        let site = plan.and_then(|p| {
            p["sites"].get(id).or_else(|| {
                // Replanning only lists future districts. Keep the original assignment
                // for a district that has already been built.
                if !s.spatial.districts.contains_key(id) {
                    return None;
                }
                p["history"]
                    .as_array()?
                    .iter()
                    .rev()
                    .find_map(|h| h["sites"].get(id))
            })
        });
        let oil = site.map(|v| &v["oil"]).unwrap_or(&Value::Null);
        let field = serde_json::from_value(oil["field"].clone()).ok();
        let members = serde_json::from_value(oil["positions"].clone()).unwrap_or_default();
        Self {
            field,
            members,
            blocked,
        }
    }
    pub(super) fn assigned(&self) -> bool {
        self.field.is_some()
    }
    fn belongs(&self, p: Tile) -> bool {
        if self.members.is_empty() {
            // Legacy plans recorded the first well, but no membership list.
            return self
                .field
                .is_some_and(|(x, y)| (x - p.0).abs().max((y - p.1).abs()) <= 64);
        }
        self.members.contains(&p)
    }
    pub(super) fn permitted(&self, p: Tile) -> bool {
        !self.blocked.iter().any(|b| b.contains_tile(p))
    }
    pub(super) fn batches(&self, ws: Vec<Well>) -> (Vec<Well>, Vec<Well>) {
        ws.into_iter()
            .filter(|&(x, y, _)| self.permitted((x, y)))
            .partition(|&(x, y, _)| self.belongs((x, y)))
    }
    pub(super) fn record(&self, entities: &[Entity]) -> Option<Json> {
        let wells: Vec<_> = entities
            .iter()
            .filter(|p| p.name == "pumpjack")
            .map(|p| (p.x + 1, p.y + 1))
            .collect();
        if wells.is_empty() {
            return None;
        }
        let off: Vec<_> = wells
            .iter()
            .filter(|&&pt| self.assigned() && !self.belongs(pt))
            .collect();
        let reason = (!off.is_empty()).then_some(
            "指定油田当前可接入的空井产能不足，已排除占用、禁建和接管失败的井，按原规则补选",
        );
        Some(json!({"field":self.field,"selected":wells,"outside":off,"fallback_reason":reason}))
    }
}

impl FluidSupplier<'_> {
    pub(super) fn oil_policy(&self) -> WellPolicy {
        let id = self.c.active_district_id();
        self.c
            .with_snap(|s| WellPolicy::from_snapshot(s, &id))
            .unwrap_or_default()
    }

    // The district inlet may be beyond the normal local survey, especially
    // when the platform extends east. Query the exact assigned field as well.
    pub(super) fn add_assigned(&self, policy: &WellPolicy, ws: &mut Vec<Well>) -> Result<()> {
        let Some((x, y)) = policy.field else {
            return Ok(());
        };
        let walls = self.well_walls()?;
        let mut seen: HashSet<_> = ws.iter().map(|w| (w.0, w.1)).collect();
        self.c.with_snap(|s| {
            seen.extend(
                s.assets
                    .assets
                    .values()
                    .filter(|e| e.name == "pumpjack")
                    .map(|e| (e.x + 1, e.y + 1)),
            )
        });
        let r = self.c.bridge().call(
            "resource_entities",
            json!({"area":[[x-65,y-65],[x+66,y+66]],"name":CRUDE,"surface":self.c.surface()}),
        )?;
        for w in lua_list(&r["entities"]) {
            let (Some(x), Some(y), Some(amount)) =
                (as_f64(&w["x"]), as_f64(&w["y"]), as_f64(&w["amount"]))
            else {
                continue;
            };
            let (x, y) = (x.floor() as i64, y.floor() as i64);
            if policy.belongs((x, y))
                && seen.insert((x, y))
                && !walls
                    .iter()
                    .any(|b| b.0 <= x + 1 && x - 1 < b.2 && b.1 <= y + 1 && y - 1 < b.3)
            {
                ws.push((x, y, amount));
            }
        }
        Ok(())
    }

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
    fn assigned_southeast_field_precedes_a_closer_well() {
        use crate::logistics::reserve;
        let mut s = crate::world::WorldSnapshot::default();
        let id = "bus-nauvis-blue";
        s.district_data.insert(
            reserve::PLAN.into(),
            json!({"sites":{(id):{"oil":{"field":[365,166],"positions":[[365,166],[362,168]]}}}}),
        );
        let policy = WellPolicy::from_snapshot(&s, id);
        let (primary, fallback) = policy.batches(vec![(-189, -193, 322737.), (362, 168, 300000.)]);
        assert_eq!(primary, [(362, 168, 300000.)]);
        assert_eq!(fallback, [(-189, -193, 322737.)]);
        let pj = make(
            &crate::rules::gamedata::bundled(),
            "pumpjack",
            -190,
            -194,
            0,
        )
        .unwrap();
        assert!(policy.record(&[pj]).unwrap()["fallback_reason"].is_string());
    }

    #[test]
    fn another_lease_rejects_wells_with_or_without_assignment() {
        use crate::logistics::reserve;
        for assigned in [true, false] {
            let mut s = crate::world::WorldSnapshot::default();
            let id = "bus-nauvis-blue";
            let mut sites =
                json!({"bus-nauvis-orbit":{"area":{"x0":-915,"y0":-207,"x1":-179,"y1":-111}}});
            if assigned {
                sites[id] = json!({"oil":{"field":[-189,-193],"positions":[[-189,-193]]}});
            }
            s.district_data
                .insert(reserve::PLAN.into(), json!({"sites":sites}));
            let policy = WellPolicy::from_snapshot(&s, id);
            let (a, b) = policy.batches(vec![(-189, -193, 322737.), (362, 168, 300000.)]);
            assert!(a.is_empty());
            assert_eq!(b, [(362, 168, 300000.)]);
        }
    }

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
