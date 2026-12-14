//! `ekv`: command-line interface for EmberKV.

use std::env;
use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::time::Instant;

use emberkv::Store;

const USAGE: &str = "\
ekv: a log-structured key-value store

USAGE:
    ekv [--dir <path>] <command> [args]

COMMANDS:
    set <key> <value>     store a value
    get <key>             print a value (exit 1 if missing)
    rm <key>              delete a key
    scan [prefix]         list keys (and values) with a prefix
    stats                 show keys, segments and reclaimable space
    compact               rewrite live data and reclaim space
    bench [n]             write and read n random keys
    shell                 interactive mode

The data directory defaults to ./ekv-data, or $EKV_DIR.";

fn main() -> ExitCode {
    let mut args: Vec<String> = env::args().skip(1).collect();
    let mut dir = env::var("EKV_DIR").unwrap_or_else(|_| "ekv-data".into());
    if args.first().map(String::as_str) == Some("--dir") {
        if args.len() < 2 {
            eprintln!("--dir needs a path");
            return ExitCode::from(2);
        }
        dir = args.remove(1);
        args.remove(0);
    }
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }

    let mut store = match Store::open(&dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error opening {dir}: {e}");
            return ExitCode::FAILURE;
        }
    };

    if args[0] == "shell" {
        return shell(&mut store);
    }
    match run(&mut store, &args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(store: &mut Store, args: &[String]) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let arg = |i: usize| {
        args.get(i)
            .map(String::as_str)
            .ok_or_else(|| format!("missing argument {i}"))
    };
    match args[0].as_str() {
        "set" => {
            store.set(arg(1)?, arg(2)?)?;
            store.flush()?;
        }
        "get" => match store.get(arg(1)?)? {
            Some(v) => println!("{}", String::from_utf8_lossy(&v)),
            None => return Ok(ExitCode::from(1)),
        },
        "rm" => {
            if !store.remove(arg(1)?)? {
                eprintln!("key not found");
                return Ok(ExitCode::from(1));
            }
            store.flush()?;
        }
        "scan" => {
            for (k, v) in store.scan_prefix(args.get(1).map_or("", String::as_str))? {
                println!(
                    "{}\t{}",
                    String::from_utf8_lossy(&k),
                    String::from_utf8_lossy(&v)
                );
            }
        }
        "stats" => {
            let s = store.stats();
            let pct = if s.total_bytes > 0 {
                100.0 * s.dead_bytes as f64 / s.total_bytes as f64
            } else {
                0.0
            };
            println!("keys:        {}", s.keys);
            println!("segments:    {}", s.segments);
            println!("disk usage:  {} bytes", s.total_bytes);
            println!("reclaimable: {} bytes ({pct:.1}%)", s.dead_bytes);
        }
        "compact" => {
            let saved = store.compact()?;
            println!("compacted, reclaimed {saved} bytes");
        }
        "bench" => bench(
            store,
            args.get(1).and_then(|n| n.parse().ok()).unwrap_or(100_000),
        )?,
        other => {
            eprintln!("unknown command '{other}'\n\n{USAGE}");
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn shell(store: &mut Store) -> ExitCode {
    println!("ekv shell. Commands: set/get/rm/scan/stats/compact, 'quit' to exit.");
    let stdin = io::stdin();
    loop {
        print!("ekv> ");
        io::stdout().flush().ok();
        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let parts: Vec<String> = line.split_whitespace().map(String::from).collect();
        match parts.first().map(String::as_str) {
            None => continue,
            Some("quit" | "exit") => break,
            Some(_) => match run(store, &parts) {
                Ok(code) if code == ExitCode::from(1) => println!("(nil)"),
                Ok(_) => {}
                Err(e) => println!("error: {e}"),
            },
        }
    }
    let _ = store.flush();
    ExitCode::SUCCESS
}

/// Tiny xorshift PRNG so the benchmark needs no dependencies.
fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn bench(store: &mut Store, n: usize) -> Result<(), Box<dyn std::error::Error>> {
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let value = vec![b'x'; 100];
    let t = Instant::now();
    for i in 0..n {
        store.set(format!("bench:{i:08}"), &value)?;
    }
    store.flush()?;
    let w = t.elapsed();
    let t = Instant::now();
    for _ in 0..n {
        let i = xorshift(&mut rng) as usize % n;
        store
            .get(format!("bench:{i:08}"))?
            .expect("bench key present");
    }
    let r = t.elapsed();
    println!("{n} writes: {:.0} ops/s", n as f64 / w.as_secs_f64());
    println!("{n} random reads: {:.0} ops/s", n as f64 / r.as_secs_f64());
    Ok(())
}
