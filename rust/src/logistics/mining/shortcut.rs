//! 新矿带已有外围路线时，只为严重回折比较一次干地地下穿越。
use super::*;
use crate::logistics::reserve::{east_areas, span, touches};

impl Supplier {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new_mine_leg(
        &self,
        belt: &str,
        start: Tile,
        d_in: i64,
        goal: Tile,
        goal_dir: i64,
        planned: &[Entity],
        avoid: &TS,
        access: Option<&TS>,
    ) -> Result<Vec<Entity>> {
        let direct = self.mine_leg(belt, start, d_in, goal, goal_dir, planned, avoid, access)?;
        // 用展开长度比较，避免把成对的地下带当成两格。小绕行保留原路，
        // 不让每条供料都多做一次分段寻路和电杆选址。
        const MIN_SAVING: i64 = 64;
        let length = span(&direct);
        let lower = (goal.0 - start.0).abs() + (goal.1 - start.1).abs() + 1;
        if length - lower < MIN_SAVING
            || length < lower + lower / 2
            || start.1 >= goal.1
            || direct.iter().any(|e| e.role == "bus-cross")
            || crate::rules::surface_ctx::canonical_planet(&self.c.surface()) != "nauvis"
        {
            return Ok(direct);
        }
        let Some(path) =
            self.mine_leg_across_bus(belt, start, d_in, goal, goal_dir, planned, avoid, access)?
        else {
            return Ok(direct);
        };
        let active = self.c.active_district_id();
        if length - span(&path) < MIN_SAVING || touches(&east_areas(&self.c, Some(&active)), &path) || touches(&crate::logistics::reserve::planned(&self.c), &path) {
            return Ok(direct);
        }
        // 穿越原本是断路兜底，能走填海路线。这里已有路，只接受干地落点。
        let pad = ROUTE_PADS[1];
        let g = self.scan_grid_cached(
            start.0.min(goal.0) - pad,
            start.1.min(goal.1) - pad,
            start.0.max(goal.0) + pad + 1,
            start.1.max(goal.1) + pad + 1,
        )?;
        if path.iter().all(|e| is_free_ch(g.at(e.tile()))) {
            return Ok(path);
        }
        Ok(direct)
    }
}

// 只登记占位。地下带、短接段和电杆的唯一所有者仍是矿线。
const OWNER_PREFIX: &str = "mine-feed:";

pub(super) fn crossing_rows(district: &str, rows: i64) -> i64 {
    let expected = match district {
        "bus-nauvis-blue" => 21,
        "bus-nauvis-military" => 18,
        "bus-nauvis-orbit" => 30,
        _ => 0,
    };
    expected.max(rows + 4)
}

impl Supplier {
    /// 在矿线写入、补矿、改线及拆除时，从仍在使用的穿越段重建占位。
    /// 电炉改造可能已在同一事务中修改总线，须保留它的其他变更。
    pub(crate) fn stage_records(&self, updates: &mut IndexMap<String, Json>) -> Result<()> {
        updates.insert(self.store_key(), self.recs_json());
        let id = self.c.active_district_id();
        let mut entries = Vec::new();
        for (sid, rec) in &self.recs {
            let mut columns = std::collections::BTreeMap::<i64, Vec<&Entity>>::new();
            for e in rec.entities.iter().filter(|e| e.role == "bus-cross") {
                columns.entry(e.x).or_default().push(e);
            }
            for (col, line) in columns {
                // 每组一对地下带，末尾另有一对穿过走廊。top/exit 是段外两格。
                let groups = line
                    .iter()
                    .filter(|e| e.ug.as_deref() == Some("input"))
                    .count() as i64
                    - 1;
                if groups < 1 {
                    continue;
                }
                let top = (col, line.iter().map(|e| e.y).min().unwrap() - 1);
                let exit = (col, line.iter().map(|e| e.y).max().unwrap() + 1);
                let anchor = rec
                    .entities
                    .iter()
                    .filter(|e| e.role == "power" && e.x.abs_diff(col) <= 2)
                    .min_by_key(|e| e.y.abs_diff(top.1))
                    .map(|e| e.tile())
                    .unwrap_or(top);
                entries.push(serde_json::to_value(
                    crate::geometry::bus_layout::CrossRec {
                        id: format!("{OWNER_PREFIX}{sid}:{col}"),
                        col,
                        groups,
                        top,
                        exit,
                        anchor,
                        fluid: None,
                        entities: vec![],
                    },
                )?);
            }
        }
        let current = updates.get(&id).cloned().or_else(|| {
            self.c
                .with_snap(|s| s.district_data.get(&id).cloned())
                .flatten()
        });
        let Some(mut blob) = current else {
            return Ok(());
        };
        let Some(bus) = blob.get_mut("bus_state").filter(|b| b.is_object()) else {
            return Ok(());
        };
        let old = bus["crossings"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut next: Vec<_> = old
            .iter()
            .filter(|cr| {
                !cr["id"]
                    .as_str()
                    .is_some_and(|v| v.starts_with(OWNER_PREFIX))
            })
            .cloned()
            .collect();
        next.extend(entries);
        if next != old {
            bus["crossings"] = Json::Array(next);
            updates.insert(id, blob);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::{config::Settings, rcon::Bridge},
        perception::scanner::PerceptionEngine,
        rules::tech::TechState,
        world::WorldStore,
    };
    use std::sync::RwLock;
    struct MapScan;
    impl Bridge for MapScan {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            if cmd != "scan_area" {
                return Ok(json!({}));
            }
            let [(x0, y0), (x1, y1)]: [Tile; 2] =
                serde_json::from_value(args["area"].clone()).unwrap();
            let rows = vec![".".repeat((x1 - x0) as usize); (y1 - y0) as usize];
            Ok(json!({"rows":rows}))
        }
    }
    fn supplier(store: Arc<WorldStore>) -> Supplier {
        let settings = Arc::new(RwLock::new(Settings::default()));
        let p = PerceptionEngine::new(
            settings.clone(),
            Arc::new(MapScan),
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(TechState::default()),
        );
        Supplier::new(LogisticsContext::new(
            settings,
            Arc::new(p),
            Some(store),
            Some("bus-nauvis-orbit".into()),
            None,
        ))
        .unwrap()
    }
    fn fixture(label: &str) -> (Supplier, BusState, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("fai-gap-{label}-{}", std::process::id()));
        let store = WorldStore::new(&dir, "nauvis");
        let mut tx = crate::world::WorldTransaction::new("gap");
        let mut st = BusState::new(0, 0);
        st.lanes.push(
            serde_json::from_value(json!({"index":0,"item":"iron-plate","fc":0,"from_west":true}))
                .unwrap(),
        );
        for x in [4, 98] {
            st.modules.push(serde_json::from_value(json!({"id":x.to_string(),"name":"test","x":x,"y":6,"width":8,"height":5,"entities":[],"ports":[]})).unwrap());
        }
        st.end_x = 106;
        tx.district_data_updates
            .insert("bus-nauvis-orbit".into(), json!({"bus_state":st}));
        tx.lease_districts.push(serde_json::from_value(json!({"district_id":"bus-nauvis-orbit","kind":"bus","bounds":{"x0":-12,"x1":228,"y0":-36,"y1":60}})).unwrap());
        store.commit(&tx, None).unwrap();
        (supplier(store), st, dir)
    }

    fn route_in_mode(s: &Supplier, mode: crate::core::BuildMode) -> Vec<Entity> {
        s.c.s.write().unwrap().build_mode = mode;
        s.new_mine_leg(
            "transport-belt",
            (90, -80),
            S,
            (90, 14),
            S,
            &[],
            &TS::default(),
            None,
        )
        .unwrap()
    }

    #[test]
    fn ghost_and_character_compare_the_same_dry_crossing_as_instant() {
        use crate::core::BuildMode::{Character, Ghost, Instant};
        let (s, _, dir) = fixture("modes");
        let instant = route_in_mode(&s, Instant);
        let ghost = route_in_mode(&s, Ghost);
        let character = route_in_mode(&s, Character);
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(span(&instant), 95);
        assert_eq!(span(&ghost), span(&instant));
        assert_eq!(span(&character), span(&instant));
        assert_eq!(ghost, instant);
        assert_eq!(character, instant);
    }

    #[test]
    fn gap_beats_reachable_west_detour_without_occupying_lane_rows() {
        let (mut s, st, dir) = fixture("lanes");
        let outer = s
            .mine_leg(
                "transport-belt",
                (90, -80),
                S,
                (90, 14),
                S,
                &[],
                &TS::default(),
                None,
            )
            .unwrap();
        let cross = route_in_mode(&s, crate::core::BuildMode::Instant);
        assert!(span(&outer) > 280);
        assert_eq!(span(&cross), 95);
        assert!(cross.iter().any(|e| e.role == "bus-cross"));
        assert!((0..30).all(|i| cross.iter().all(|e| e.y != st.geom().lane_row(i))));
        let rec: SupplyRec = serde_json::from_value(
            json!({"id":"feed","target":[90,14],"items":["coal"],"d":8,"entities":cross}),
        )
        .unwrap();
        s.recs.insert("feed".into(), rec);
        s.save().unwrap();
        let mut bus = BusManager::new(s.c.bus_state(None).unwrap(), s.data());
        assert_eq!(bus.state.crossings.len(), 1);
        let cr = &bus.state.crossings[0];
        assert!(cr.entities.is_empty());
        assert!(cr.groups * GROUP >= 30);
        assert_eq!(cr.col, 90);
        assert!(!bus.cross_candidates(&bus.state).contains(&90));
        assert!(bus.crossing_stub_shortfalls(&bus.state, 29).is_empty());
        for i in 1..30 {
            bus.add_lane(&format!("input-{i}"), 1.).unwrap();
        }
        let occupied: HashSet<_> = cross.iter().flat_map(Entity::tiles).collect();
        let layout = bus.full_layout().unwrap();
        assert!(!layout
            .entities
            .iter()
            .any(|e| e.role == "bus-cross" || e.tiles().any(|t| occupied.contains(&t))));
        assert!(bus.validate(&bus.state).ok());
        // 改线和拆除在同一批次释放旧列，保留电炉改造一并提交的车道。
        for e in &mut s.recs["feed"].entities {
            e.x += 1;
        }
        let mut tx = crate::world::WorldTransaction::new("reroute");
        tx.district_data_updates
            .insert("bus-nauvis-orbit".into(), json!({"bus_state":bus.state}));
        s.stage_records(&mut tx.district_data_updates).unwrap();
        s.c.store.as_ref().unwrap().commit_tx(&tx, None).unwrap();
        let moved = s.c.bus_state(None).unwrap();
        assert_eq!(moved.rows(), 30);
        assert_eq!(moved.crossings.len(), 1);
        assert_eq!(moved.crossings[0].col, 91);
        s.forget("feed").unwrap();
        s.save().unwrap();
        assert!(s.c.bus_state(None).unwrap().crossings.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn crossing_covers_expected_lane_growth_without_shrinking_large_buses() {
        assert_eq!(crossing_rows("bus-nauvis-blue", 1), 21);
        assert_eq!(crossing_rows("bus-nauvis-military", 1), 18);
        assert_eq!(crossing_rows("bus-nauvis-orbit", 1), 30);
        assert_eq!(crossing_rows("bus-nauvis-blue", 32), 36);
    }
}
