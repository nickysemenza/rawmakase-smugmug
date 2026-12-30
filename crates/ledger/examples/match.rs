use std::env;
use std::path::PathBuf;
use std::process;
use std::time::Instant;

use contract::Ledger;
use ledger::Store;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: {} <lightroom.lrcat> <catalog.rawmakase>", args[0]);
        process::exit(2);
    }

    let lrcat = PathBuf::from(&args[1]);
    let rawmakase = PathBuf::from(&args[2]);

    let dir = match tempfile::tempdir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: failed to create temporary directory: {e}");
            process::exit(1);
        }
    };
    let store = match Store::open(dir.path().join("ledger.sqlite")) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: failed to open ledger: {e}");
            process::exit(1);
        }
    };

    let started = Instant::now();
    let report = match store.import(&lrcat, &rawmakase, None) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            process::exit(1);
        }
    };
    let elapsed = started.elapsed();

    println!("Dry-run import report ({elapsed:.2?}):");
    println!("  published:      {}", report.published);
    println!("  matched:        {}", report.matched);
    println!("  photos:         {}", report.photos);
    println!("  galleries:      {}", report.galleries);
    println!("  other_services: {}", report.other_services);
    println!("  already_known:  {}", report.already_known);
    println!("  missing:        {}", report.missing);
    println!("  plan:           {}", report.plan);
    println!("  problems:       {}", report.problems.len());
    for line in &report.problems {
        println!("    - {line}");
    }
}
