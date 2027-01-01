//! The files a card's pages are written with but does not carry: pictures,
//! fonts, style sheets, libraries, whole pages. Which ones they are is read
//! from the card alone; someone else brings them.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::LazyLock,
};

use regex::Regex;
use serde::Serialize;
use sha2::{Digest, Sha256};

/// What is at an address, for whoever has it.
pub type Library<'l> = &'l dyn Fn(&str) -> Option<Vec<u8>>;

/// A file a page of the card needs.
#[derive(Debug, Serialize)]
pub struct File {
    /// As the card writes it.
    pub address: String,
    /// SHA-256 of what is there. Absent when nobody brought it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub kind: &'static str,
    pub bytes: usize,
    /// JSON pointers to the texts that need it.
    pub used_by: BTreeSet<String>,
}

/// Every address a text needs, and those it only makes up during play.
#[derive(Debug, Default, PartialEq)]
pub struct Needs {
    pub files: BTreeSet<String>,
    pub made_up: BTreeSet<String>,
}

const MOST: usize = 300;
const DEEPEST: usize = 3;
const MOST_CHOICES: usize = 60;

static ADDRESS: LazyLock<Regex> = LazyLock::new(|| regex(r#"https?://(?:\$\{[^}]*\}|\$<[^>]*>|[^\s"'`<>()\\])+"#));
static ASSET: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\.(png|jpe?g|webp|gif|avif|svg|ico|woff2?|ttf|otf|eot|mp3|ogg|wav|m4a|flac|mp4|webm|css|m?js|html?|json|txt)([?#]|$)"));
static ASKS: LazyLock<Regex> = LazyLock::new(|| {
    regex(r#"(?i)(\bsrc\s*=\s*["']?|\burl\(\s*["']?|@import\s+["']|\.load\(\s*["'`]|\bfetch\(\s*["'`]|\bimport\s*\(?\s*["']|\bfrom\s*["']|<link\b[^<>]*\bhref\s*=\s*["']?|["'`]GET["'`]\s*,\s*["'`])$"#)
});
static LINK: LazyLock<Regex> = LazyLock::new(|| regex(r#"(?i)<a\b[^<>]*\bhref\s*=\s*["']?$"#));
static GROUP: LazyLock<Regex> = LazyLock::new(|| regex(r"\$(\d|<)"));
static BESIDE: LazyLock<Regex> = LazyLock::new(|| regex(r#"(?:url\(\s*["']?|@import\s+["'])([^"')\s]+)"#));

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("the pattern is fixed")
}

/// `find` is the pattern whose groups `$1`… stand for in the text.
pub fn needs(text: &str, find: &str) -> Needs {
    let text = regex(r"(?s)<!--.*?-->").replace_all(text, "");
    let mut out = Needs::default();
    for found in ADDRESS.find_iter(&text) {
        let before = &text[floor(&text, found.start().saturating_sub(200))..found.start()];
        // Inside quotes the address runs to the closing one, brackets and all.
        let end = match before.chars().last() {
            Some(quote @ ('"' | '\'' | '`')) => text[found.end()..].find([quote, '\n', '<', '>']).filter(|more| text[found.end() + more..].starts_with(quote) && !text[found.end()..found.end() + more].contains([',', '"', '\''])).map_or(found.end(), |more| found.end() + more),
            _ => found.end(),
        };
        let whole = text[found.start()..end].trim_end().replace("&amp;", "&").trim_end_matches([',', ';', '.']).to_string();
        // A link the reader may follow is not a file of the page.
        if LINK.is_match(before) {
            continue;
        }
        let asked = ASKS.is_match(before);
        let after = text[end..].trim_start_matches(['"', '\'', '`']).trim_start();
        let joined = text[end..].starts_with(['"', '\'', '`']) && after.starts_with('+');
        if !asked && !joined && !ASSET.is_match(&whole) {
            continue;
        }
        if joined && !ASSET.is_match(&whole) || whole.contains("${") || whole.contains("{{") {
            out.made_up.insert(whole);
        } else if whole.contains('$') && GROUP.is_match(&whole) {
            match choices(&whole, find) {
                Some(all) => out.files.extend(all),
                None => drop(out.made_up.insert(whole)),
            }
        } else if url::Url::parse(&whole).is_ok() {
            out.files.insert(whole);
        }
    }
    out
}

fn floor(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The address once for every text its groups can match, when the pattern
/// lists them: `(happy|sad)`.
fn choices(address: &str, find: &str) -> Option<Vec<String>> {
    let groups = groups(find);
    let mut all = vec![address.to_string()];
    for (number, listed) in groups.iter().enumerate() {
        let mark = regex(&format!(r"\${}(\D|$)", number + 1));
        if !mark.is_match(address) {
            continue;
        }
        let listed = listed.as_ref()?;
        all = all.iter().flat_map(|one| listed.iter().map(|choice| mark.replace_all(one, |found: &regex::Captures| format!("{choice}{}", &found[1])).into_owned())).collect();
        if all.len() > MOST_CHOICES {
            return None;
        }
    }
    (!all.iter().any(|one| GROUP.is_match(one))).then_some(all)
}

/// What each capturing group of a pattern can match, when that is a list.
fn groups(find: &str) -> Vec<Option<Vec<String>>> {
    let (mut out, mut open) = (Vec::new(), Vec::new());
    let mut chars = find.char_indices();
    let mut in_class = false;
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => drop(chars.next()),
            '[' => in_class = true,
            ']' => in_class = false,
            '(' if !in_class => {
                let inside = &find[at + 1..];
                let named = inside.starts_with("?<") && !inside.starts_with("?<=") && !inside.starts_with("?<!");
                let number = (!inside.starts_with('?') || named).then(|| {
                    out.push(None);
                    out.len() - 1
                });
                let from = if named { at + 1 + inside.find('>').map_or(0, |end| end + 1) } else { at + 1 };
                open.push((number, from));
            }
            ')' if !in_class => {
                let Some((number, from)) = open.pop() else { continue };
                let repeated = find[at + 1..].starts_with(['*', '+', '?', '{']);
                let inside = &find[from..at];
                if let Some(number) = number
                    && !repeated
                    && !inside.is_empty()
                    && !inside.contains(['\\', '[', '(', '.', '*', '+', '?', '{', '^', '$'])
                {
                    out[number] = Some(inside.split('|').map(str::to_string).collect());
                }
            }
            _ => {}
        }
    }
    out
}

/// What a file is, from its own first bytes and then its name: what a server
/// says about it is not kept with it.
pub fn kind(address: &str, body: &[u8]) -> &'static str {
    let starts = |mark: &[u8]| body.starts_with(mark);
    if starts(b"\x89PNG") {
        return "image/png";
    } else if starts(b"\xff\xd8\xff") {
        return "image/jpeg";
    } else if starts(b"GIF8") {
        return "image/gif";
    } else if starts(b"RIFF") && body.get(8..12) == Some(b"WEBP") {
        return "image/webp";
    } else if starts(b"RIFF") && body.get(8..12) == Some(b"WAVE") {
        return "audio/wav";
    } else if matches!(body.get(4..12), Some(b"ftypavif" | b"ftypavis")) {
        return "image/avif";
    } else if body.get(4..8) == Some(b"ftyp") {
        return if address.contains(".m4a") { "audio/mp4" } else { "video/mp4" };
    } else if starts(b"wOF2") {
        return "font/woff2";
    } else if starts(b"wOFF") {
        return "font/woff";
    } else if starts(b"\0\x01\0\0") || starts(b"true") {
        return "font/ttf";
    } else if starts(b"OTTO") {
        return "font/otf";
    } else if starts(b"OggS") {
        return "audio/ogg";
    } else if starts(b"ID3") || starts(b"\xff\xfb") || starts(b"\xff\xf3") {
        return "audio/mpeg";
    } else if starts(b"fLaC") {
        return "audio/flac";
    } else if starts(b"\x1a\x45\xdf\xa3") {
        return "video/webm";
    }
    let Ok(text) = std::str::from_utf8(body) else { return "application/octet-stream" };
    let name = address.split(['?', '#']).next().unwrap_or_default().to_lowercase();
    let lead = text.trim_start_matches('\u{feff}').trim_start();
    let begins = |mark: &str| lead.get(..mark.len()).is_some_and(|start| start.eq_ignore_ascii_case(mark));
    if name.ends_with(".svg") || begins("<svg") {
        "image/svg+xml"
    } else if name.ends_with(".css") || text.contains("@font-face") && !begins("<") {
        "text/css"
    } else if name.ends_with(".js") || name.ends_with(".mjs") {
        "text/javascript"
    } else if name.ends_with(".json") {
        "application/json"
    } else if begins("<") {
        "text/html"
    } else {
        "text/plain"
    }
}

/// Whether the address is of a font. Text stays readable without it.
pub fn is_font(address: &str) -> bool {
    let name = address.split(['?', '#']).next().unwrap_or_default();
    ["woff2", "woff", "ttf", "otf", "eot"].iter().any(|end| name.rsplit('.').next().is_some_and(|own| own.eq_ignore_ascii_case(end)))
}

pub fn hash(body: &[u8]) -> String {
    Sha256::digest(body).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Everything a text needs, and what those files need in turn.
pub fn collect(text: &str, find: &str, from: &str, library: Library, files: &mut BTreeMap<String, File>) -> BTreeSet<String> {
    let first = needs(text, find);
    let mut made_up = first.made_up;
    let mut queue: VecDeque<_> = first.files.into_iter().map(|address| (address, 0)).collect();
    let mut seen = BTreeSet::new();
    while let Some((address, depth)) = queue.pop_front() {
        if !seen.insert(address.clone()) {
            continue;
        }
        if let Some(file) = files.get_mut(&address) {
            file.used_by.insert(from.into());
        } else {
            let body = if files.len() < MOST { library(&address) } else { None };
            let kind = body.as_deref().map_or("", |body| kind(&address, body));
            files.insert(address.clone(), File { hash: body.as_deref().map(hash), kind, bytes: body.map_or(0, |body| body.len()), used_by: [from.to_string()].into(), address: address.clone() });
        }
        // Libraries mention addresses they never ask for; pages and style
        // sheets mean the ones they name.
        let kind = files[&address].kind;
        if depth >= DEEPEST || !matches!(kind, "text/html" | "text/css" | "text/plain") {
            continue;
        }
        let Some(inside) = library(&address).and_then(|body| String::from_utf8(body).ok()) else { continue };
        let more = needs(&inside, "");
        made_up.extend(more.made_up);
        queue.extend(more.files.into_iter().map(|address| (address, depth + 1)));
        if kind == "text/css"
            && let Ok(base) = url::Url::parse(&address)
        {
            for path in BESIDE.captures_iter(&inside) {
                if !path[1].contains(':') && !path[1].starts_with('#')
                    && let Ok(whole) = base.join(&path[1])
                {
                    queue.push_back((whole.to_string(), depth + 1));
                }
            }
        }
    }
    made_up
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(all: &[&str]) -> BTreeSet<String> {
        all.iter().map(|one| one.to_string()).collect()
    }

    #[test]
    fn what_a_page_shows_or_loads_is_needed_and_what_it_links_to_is_not() {
        let found = needs(
            r#"<!-- https://x.example/old.png --><a href="https://x.example/me.html">me</a> <img src="https://x.example/show?id=1&amp;n=2">
            <style>@import url('https://x.example/f.css'); a { background: url(https://x.example/b.webp) }</style>
            <script>$('body').load('https://x.example/page'); const see = 'https://x.example/about', more = 'https://x.example/d (1).png'; const pic = "https://x.example/c.png";</script>"#,
            "",
        );
        assert_eq!(found.files, set(&["https://x.example/show?id=1&n=2", "https://x.example/f.css", "https://x.example/b.webp", "https://x.example/page", "https://x.example/c.png", "https://x.example/d (1).png"]));
        assert_eq!(found.made_up, set(&[]));
    }

    #[test]
    fn a_picture_chosen_from_a_list_is_every_picture_in_it() {
        let text = r#"<img src="https://x.example/$1/$2.png">"#;
        let found = needs(text, r"/\[(?:face):(amy|bo)\|(happy|sad)\]/g");
        assert_eq!(found.files, set(&["https://x.example/amy/happy.png", "https://x.example/amy/sad.png", "https://x.example/bo/happy.png", "https://x.example/bo/sad.png"]));
        for open in [r"/\[(.*?)\|(happy|sad)\]/g", r"/(amy|bo)+(happy)/", r"/(a.y|bo)(happy)/", r"/(amy)/"] {
            let found = needs(text, open);
            assert_eq!((found.files.len(), found.made_up.len()), (0, 1), "{open}");
        }
    }

    #[test]
    fn an_address_put_together_in_play_is_said_so() {
        let found = needs("i.src = 'https://x.example/' + name; j.src = `https://x.example/${mood}.png`", "");
        assert_eq!(found.made_up, set(&["https://x.example/", "https://x.example/${mood}.png"]));
        assert_eq!(found.files, set(&[]));
    }

    #[test]
    fn a_style_sheet_brings_what_it_names_beside_itself() {
        let library = |address: &str| match address {
            "https://x.example/a/s.css" => Some(b"@import 'two.css'; i { background: url(../p.png) }".to_vec()),
            "https://x.example/a/two.css" => Some(b"@font-face { src: url(f.woff2) }".to_vec()),
            "https://x.example/p.png" => Some(b"\x89PNG".to_vec()),
            _ => None,
        };
        let mut files = BTreeMap::new();
        collect(r#"<link rel="stylesheet" href="https://x.example/a/s.css">"#, "", "/x", &library, &mut files);
        let found: Vec<_> = files.values().map(|file| (file.address.as_str(), file.kind, file.hash.is_some())).collect();
        assert_eq!(found, [("https://x.example/a/f.woff2", "", false), ("https://x.example/a/s.css", "text/css", true), ("https://x.example/a/two.css", "text/css", true), ("https://x.example/p.png", "image/png", true)]);
    }
}
