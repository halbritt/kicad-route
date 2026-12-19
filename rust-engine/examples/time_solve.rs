//! Measure the typed solver on a retained input and require the complete
//! output to match the independent, single-threaded replay.
use kicad_route_engine::{model::Input, request_sha256, run_with_thermal_contacts_and_threads};
use std::{env, fs, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let (Some(request), Some(reference), None) = (args.next(), args.next(), args.next()) else {
        return Err("usage: time_solve REQUEST.json REPLAY.json".into());
    };
    let bytes = fs::read(request)?;
    let digest = request_sha256(&bytes).ok_or("request exceeds size limit")?;
    let input: Input = serde_json::from_slice(&bytes)?;
    let contacts = Default::default();

    let start = Instant::now();
    let mut result = run_with_thermal_contacts_and_threads(input, None, &contacts, 1);
    let elapsed = start.elapsed().as_nanos();

    result.request_sha256 = Some(digest);
    let mut encoded = serde_json::to_vec_pretty(&result)?;
    encoded.push(b'\n');
    if encoded != fs::read(reference)? {
        return Err("solve differs from the reference replay".into());
    }
    let sample = serde_json::json!({
        "solve_ns": elapsed,
        "expanded_states": result.expanded_states,
        "work_used": result.work_used,
        "status": result.status
    });
    println!("{sample}");
    Ok(())
}
