use fai::geometry::templates::platform::{check_platform, platform_layout};
use fai::rules::gamedata::bundled_space_age;
use serde_json::json;

fn main() {
    let data = bundled_space_age();
    let lay = platform_layout("aquilo_cruiser", &data).expect("aquilo_cruiser layout");
    let mut ghost = lay.ghost_spec();
    let stores = lay.hub_stores();
    if let Some(obj) = ghost.as_object_mut() {
        obj.insert("hub_stores".into(), json!(stores));
    }
    let throttle = lay.throttle_spec().unwrap_or(json!({}));
    let speed = throttle.get("limit_km_s").and_then(|v| v.as_i64()).unwrap_or(0);
    let out = json!({
        "fixture_layout_source": "rust aquilo_cruiser template",
        "name": "aquilo_cruiser",
        "route_tier": "aquilo",
        "speed_limit_km_s": speed,
        "hub_slots": lay.hub_slots(),
        "hub_stores": stores,
        "bill": lay.bill(),
        "check_errors": check_platform(&lay, &data),
        "store_departure_fractions": lay.store_departure_fractions(),
        "way_home_floors": lay.way_home_floors(),
        "way_home_stop": lay.way_home_stop(),
        "ghost": ghost,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
}
