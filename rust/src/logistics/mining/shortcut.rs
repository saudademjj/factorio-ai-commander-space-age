//! 新矿带已有外围路线时，只为严重回折比较一次干地地下穿越。
use super::*;
use crate::logistics::reserve::{areas, span, touches};

impl Supplier {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new_mine_leg(
        &self,
        instant: bool,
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
        if !instant
            || length - lower < MIN_SAVING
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
        if length - span(&path) < MIN_SAVING || touches(&areas(&self.c, Some(&active)), &path) {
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
            None,
            None,
        ))
        .unwrap()
    }
    #[test]
    fn gap_beats_reachable_west_detour_without_occupying_lane_rows() {
        let dir = std::env::temp_dir().join(format!("fai-gap-{}", std::process::id()));
        let store = WorldStore::new(&dir, "nauvis");
        let mut tx = crate::world::WorldTransaction::new("gap");
        let mut st = BusState::new(0, 0);
        st.lanes
            .push(serde_json::from_value(json!({"index":0,"item":"iron-plate","fc":4})).unwrap());
        for x in [4, 98] {
            st.modules.push(serde_json::from_value(json!({"id":x.to_string(),"name":"test","x":x,"y":6,"width":8,"height":5,"entities":[],"ports":[]})).unwrap());
        }
        st.end_x = 106;
        tx.district_data_updates
            .insert("bus-main".into(), json!({"bus_state":st}));
        tx.lease_districts.push(serde_json::from_value(json!({"district_id":"bus-main","kind":"bus","bounds":{"x0":-12,"x1":228,"y0":-36,"y1":60}})).unwrap());
        store.commit(&tx, None).unwrap();
        let s = supplier(store);
        let leg = |new| {
            s.new_mine_leg(
                new,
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
        };
        let outer = leg(false);
        let cross = leg(true);
        std::fs::remove_dir_all(dir).unwrap();
        assert!(span(&outer) > 280);
        assert_eq!(span(&cross), 95);
        assert!(cross.iter().any(|e| e.role == "bus-cross"));
        assert!((0..24).all(|i| cross.iter().all(|e| e.y != st.geom().lane_row(i))));
    }
}
