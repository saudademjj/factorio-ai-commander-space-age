//! Offline, read-only evaluation. Pass a world JSON and a charted chunk JSONL.
use std::{env, fs};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let ledger = serde_json::from_str(&fs::read_to_string(args.next().ok_or("missing world")?)?)?;
    let chunks = fs::read_to_string(args.next().ok_or("missing survey")?)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<_>, _>>()?;
    let result = fai::execution::site_plan::analyze(
        &ledger,
        &chunks,
        &fai::rules::gamedata::bundled_space_age(),
    )?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}
