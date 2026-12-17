//! Offline, read-only evaluation. Pass a world JSON and a surveyed chunk JSONL.
use std::{env, fs};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let ledger = serde_json::from_str(&fs::read_to_string(args.next().ok_or("missing world")?)?)?;
    let mut chunks: Vec<serde_json::Value> =
        fs::read_to_string(args.next().ok_or("missing survey")?)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<_>, _>>()?;
    let expanded = match args.next().as_deref() {
        None => false,
        Some("--expanded") => true,
        _ => return Err("expected --expanded or no flag".into()),
    };
    if !expanded {
        chunks.retain(|c| {
            ["x", "y"]
                .iter()
                .all(|&key| c[key].as_i64().is_none_or(|v| (-768..768).contains(&v)))
        });
    }
    let mut result = fai::execution::site_plan::analyze(
        &ledger,
        &chunks,
        &fai::rules::gamedata::bundled_space_age(),
    )?;
    result["scope"] = serde_json::json!(if expanded { "expanded" } else { "spawn_768" });
    if expanded || chunks.len() != 2304 {
        result["threshold_only"] = result["pass"].take();
        result["pass"] = serde_json::Value::Null;
    }
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}
