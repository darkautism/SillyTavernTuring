use std::{collections::BTreeMap, path::{Path, PathBuf}, process::ExitCode};

const USAGE: &str = "stt <card.json|card.png>   print data, state, rules and residue as JSON\nstt check <file or folder>…   report how much is left over; fails unless nothing is\n\n--fetch <folder>   also bring the files the card refers to from the web; they are kept in the folder and never run";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let store = match args.iter().position(|arg| arg == "--fetch") {
        Some(at) if at + 1 < args.len() => {
            let folder = PathBuf::from(args.drain(at..at + 2).nth(1).expect("two were taken"));
            if let Err(error) = std::fs::create_dir_all(&folder) {
                eprintln!("cannot keep fetched files: {error}");
                return ExitCode::FAILURE;
            }
            Some(folder)
        }
        _ => None,
    };
    let extract = |card: Vec<u8>| read(&card, store.as_deref());
    match args.split_first() {
        Some((first, paths)) if first == "check" && !paths.is_empty() => check(paths, &extract),
        Some((path, [])) if path != "check" && !path.starts_with('-') => match std::fs::read(path).map_err(|e| e.to_string()).and_then(extract) {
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

#[cfg(not(feature = "fetch"))]
fn read(card: &[u8], _: Option<&Path>) -> Result<stt::Extraction, String> {
    stt::extract(card)
}

/// Files are kept under their address, so later runs read the same version;
/// `index.tsv` records each with its hash. One that could not be brought is
/// remembered by an empty `.missing` beside it; delete that to ask again.
#[cfg(feature = "fetch")]
fn read(card: &[u8], folder: Option<&Path>) -> Result<stt::Extraction, String> {
    use std::io::Write;
    let Some(folder) = folder else { return stt::extract(card) };
    let limits = stt::fetch::Limits::default();
    let web = stt::fetch::Web::new(limits.file);
    let get = |address: &str| {
        let whole = url::Url::parse(address).ok()?;
        let name = stt::files::hash(whole.as_str().as_bytes());
        let (file, missing) = (folder.join(&name), folder.join(format!("{name}.missing")));
        if let Ok(body) = std::fs::read(&file) {
            return Some(body);
        }
        if missing.exists() {
            return None;
        }
        match web.get(address) {
            Ok(body) => {
                std::fs::write(&file, &body).ok()?;
                let mut index = std::fs::OpenOptions::new().create(true).append(true).open(folder.join("index.tsv")).ok()?;
                // In one write, since many threads add lines.
                index.write_all(format!("{name}\t{}\t{whole}\n", stt::files::hash(&body)).as_bytes()).ok()?;
                Some(body)
            }
            Err(reason) => {
                std::fs::write(missing, format!("{whole}\n{reason}\n")).ok()?;
                None
            }
        }
    };
    stt::fetch::gather(card, limits, &get).map(|(found, _)| found)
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

fn check(paths: &[String], extract: &dyn Fn(Vec<u8>) -> Result<stt::Extraction, String>) -> ExitCode {
    let mut all = Vec::new();
    paths.iter().for_each(|path| files(Path::new(path), &mut all));
    let (mut clean, mut read, mut left, mut input, mut paged, mut pages) = (0, 0, 0, 0, 0, 0);
    let mut reasons: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    for path in &all {
        let found = match std::fs::read(path).map_err(|e| e.to_string()).and_then(extract) {
            Ok(found) => found,
            Err(error) => {
                *skipped.entry(error.split(':').next().unwrap_or_default().to_string()).or_default() += 1;
                continue;
            }
        };
        read += 1;
        input += found.ledger.input;
        left += found.ledger.residue;
        pages += found.ledger.pages;
        if found.residue.is_empty() {
            clean += 1;
            paged += usize::from(found.ledger.pages > 0);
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
    println!("{paged} of those hold pages kept whole; {pages} bytes are such pages");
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
