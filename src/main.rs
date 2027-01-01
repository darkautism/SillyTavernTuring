#[cfg(feature = "fetch")]
mod fetch;

use std::{collections::BTreeMap, path::{Path, PathBuf}, process::ExitCode};

const USAGE: &str = "stt <card.json|card.png>   print data, state, rules and residue as JSON\nstt check <file or folder>…   report how much is left over; fails unless nothing is\n\n--fetch <folder>   also read code the card loads from the web; it is kept in the folder and never run";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(feature = "fetch")]
    let store = match args.iter().position(|arg| arg == "--fetch") {
        Some(at) if at + 1 < args.len() => {
            let folder = args.drain(at..at + 2).nth(1).expect("two were taken");
            match fetch::Store::open(folder.into()) {
                Ok(store) => Some(store),
                Err(error) => {
                    eprintln!("cannot keep fetched code: {error}");
                    return ExitCode::FAILURE;
                }
            }
        }
        _ => None,
    };
    let library = |address: &str| -> Option<String> {
        #[cfg(feature = "fetch")]
        return store.as_ref()?.get(address);
        #[cfg(not(feature = "fetch"))]
        return { let _ = address; None };
    };
    match args.split_first() {
        Some((first, paths)) if first == "check" && !paths.is_empty() => check(paths, &library),
        Some((path, [])) if path != "check" && !path.starts_with('-') => match std::fs::read(path).map_err(|e| e.to_string()).and_then(|bytes| stt::extract_with(&bytes, &library)) {
            Ok(found) => {
                println!("{}", serde_json::to_string_pretty(&found).expect("the result is plain JSON"));
                if !found.residue.is_empty() {
                    eprintln!("residue: {}", found.residue.len());
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{path}: {error}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("{USAGE}");
            ExitCode::FAILURE
        }
    }
}

fn files(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_dir() {
        let mut inside: Vec<_> = std::fs::read_dir(path).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
        inside.sort();
        inside.iter().for_each(|path| files(path, out));
    } else if path.extension().is_some_and(|kind| kind == "json" || kind == "png") {
        out.push(path.to_path_buf());
    }
}

fn check(paths: &[String], library: stt::script::Library) -> ExitCode {
    let mut all = Vec::new();
    paths.iter().for_each(|path| files(Path::new(path), &mut all));
    let (mut clean, mut read, mut left, mut input) = (0, 0, 0, 0);
    let mut reasons: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    for path in &all {
        let found = match std::fs::read(path).map_err(|e| e.to_string()).and_then(|bytes| stt::extract_with(&bytes, library)) {
            Ok(found) => found,
            Err(error) => {
                *skipped.entry(error.split(':').next().unwrap_or_default().to_string()).or_default() += 1;
                continue;
            }
        };
        read += 1;
        input += found.ledger.input;
        left += found.ledger.residue;
        if found.residue.is_empty() {
            clean += 1;
        } else {
            println!("{}  {} left", path.display(), found.residue.len());
        }
        let mut here = std::collections::BTreeSet::new();
        for item in &found.residue {
            let count = reasons.entry(item.reason.clone()).or_default();
            count.0 += 1;
            count.1 += usize::from(here.insert(item.reason.clone()));
        }
    }
    println!("\n{clean} of {read} files leave nothing; {left} of {input} bytes are residue");
    let mut reasons: Vec<_> = reasons.into_iter().collect();
    reasons.sort_by_key(|(_, (count, _))| std::cmp::Reverse(*count));
    for (reason, (count, files)) in reasons {
        println!("{count:6} in {files:4} files  {reason}");
    }
    for (reason, count) in skipped {
        println!("skipped {count}: {reason}");
    }
    if clean == read && read > 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
