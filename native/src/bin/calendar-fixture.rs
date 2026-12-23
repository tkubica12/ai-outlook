fn main() {
    let result = run();
    if let Err(error) = result {
        eprintln!("Calendar fixture: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args_os().skip(1);
    let root = args
        .next()
        .map(std::path::PathBuf::from)
        .ok_or("Usage: calendar-fixture <new-tomlook-fixture-directory> <200|5000>")?;
    let count = args
        .next()
        .and_then(|value| value.to_str().and_then(|value| value.parse().ok()))
        .ok_or("Fixture count must be 200 or 5000")?;
    let storage = match args.next() {
        Some(flag) if flag == "--measure-storage" => true,
        None => false,
        _ => return Err("Expected --measure-storage or no extra argument".into()),
    };
    if args.next().is_some() {
        return Err("Unexpected fixture argument".into());
    }
    let root = std::path::absolute(root).map_err(|error| error.to_string())?;
    let manifest = tomlook::fixture_cache::seed(&root, count)?;
    if storage {
        return measure_storage(&root, count);
    }
    println!(
        "{}",
        serde_json::to_string(&manifest).map_err(|error| error.to_string())?
    );
    Ok(())
}

fn measure_storage(root: &std::path::Path, count: usize) -> Result<(), String> {
    let _ownership = tomlook::instance::acquire(root)?;
    let mut store = tomlook::storage::Store::open(root)?;
    let owner = "benchmark@example.invalid";
    let mut calendar = store.save_workiq_calendar(&store.calendar()?, owner)?;
    for size in [1, 50] {
        let mut elapsed = Vec::new();
        for iteration in 0..=7 {
            let mut edits = calendar.events[..size].to_vec();
            for event in &mut edits {
                event.title = format!("Synthetic {size} {iteration} {}", event.id);
            }
            let start = std::time::Instant::now();
            let next = store.patch_calendar(Some(&calendar), owner, &edits, &[])?;
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            if iteration > 0 {
                elapsed.push(ms);
            }
            calendar = next;
        }
        let reloaded = store.calendar()?;
        if calendar.events.len() != count || reloaded.events != calendar.events
            || reloaded.coverage != tomlook::calendar::fixture_coverage()
        {
            return Err("Storage benchmark read-back mismatch".into());
        }
        elapsed.sort_by(f64::total_cmp);
        println!("{}", serde_json::json!({"events":count, "batch":size, "median_ms":elapsed[3]}));
    }
    Ok(())
}
