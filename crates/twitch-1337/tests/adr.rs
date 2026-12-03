//! Enforces the ADR format described in `docs/adr/README.md`.
#![expect(
    clippy::unwrap_used,
    reason = "test helpers fail loudly on unreadable repo files"
)]

use std::{collections::BTreeMap, fs, path::PathBuf, process::Command};

use jiff::civil::Date;
use serde::Deserialize;

/// Allowed `##` sections, in the required order.
const SECTIONS: [&str; 8] = [
    "Context",
    "Decision drivers",
    "Considered options",
    "Decision",
    "Pros and cons of the options",
    "Confirmation",
    "Consequences",
    "Amendments",
];
const REQUIRED: [&str; 3] = ["Context", "Decision", "Consequences"];
/// ADRs from this number on must have `## Considered options`.
const OPTIONS_REQUIRED_FROM: u16 = 21;
const INDEX_START: &str = "<!-- adr-index:start -->\n";
const INDEX_END: &str = "<!-- adr-index:end -->";
const CITED_EXTENSIONS: [&str; 7] = ["rs", "md", "toml", "yml", "yaml", "html", "py"];

#[derive(Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Status {
    Accepted,
    Superseded,
    Deprecated,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct FrontMatter {
    status: Status,
    #[serde(rename = "date")]
    _date: Date,
    summary: String,
    #[serde(default)]
    supersedes: Vec<String>,
    #[serde(default)]
    superseded_by: Vec<String>,
    #[serde(default)]
    amends: Vec<String>,
    #[serde(default)]
    amended_by: Vec<String>,
    #[serde(default)]
    relates: Vec<String>,
}

struct Adr {
    file: String,
    fm: FrontMatter,
}

type Links = fn(&FrontMatter) -> &[String];

/// Link fields that need a back-link: (field, name, inverse field, inverse name).
const BACK_LINKS: [(Links, &str, Links, &str); 4] = [
    (
        |f| &f.supersedes,
        "supersedes",
        |f| &f.superseded_by,
        "superseded-by",
    ),
    (
        |f| &f.superseded_by,
        "superseded-by",
        |f| &f.supersedes,
        "supersedes",
    ),
    (|f| &f.amends, "amends", |f| &f.amended_by, "amended-by"),
    (|f| &f.amended_by, "amended-by", |f| &f.amends, "amends"),
];

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn adr_id(number: u16) -> String {
    format!("ADR-{number:04}")
}

/// Parses one ADR; pushes format errors and returns the ADR if its front matter parsed.
fn parse(file: &str, text: &str, errors: &mut Vec<String>) -> Option<(u16, Adr)> {
    let Some(number) = file
        .split_once('-')
        .filter(|(n, _)| n.len() == 4)
        .and_then(|(n, _)| n.parse::<u16>().ok())
    else {
        errors.push(format!("{file}: name must be NNNN-slug.md"));
        return None;
    };
    let Some((yaml, body)) = text
        .strip_prefix("---\n")
        .and_then(|t| t.split_once("\n---\n"))
    else {
        errors.push(format!("{file}: missing `---` YAML front matter"));
        return None;
    };
    let fm: FrontMatter = match serde_norway::from_str(yaml) {
        Ok(fm) => fm,
        Err(e) => {
            errors.push(format!("{file}: front matter: {e}"));
            return None;
        }
    };

    let id = adr_id(number);
    let h1 = body.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    if !h1.starts_with(&format!("# {id}: ")) {
        errors.push(format!(
            "{file}: first line after front matter must be `# {id}: <title>`"
        ));
    }
    if fm.summary.trim().is_empty() || fm.summary.contains('|') {
        errors.push(format!(
            "{file}: summary must be non-empty and contain no `|`"
        ));
    }

    let mut in_fence = false;
    let mut last = None;
    let mut seen = Vec::new();
    for line in body.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
        }
        let Some(heading) = line.strip_prefix("## ").filter(|_| !in_fence) else {
            continue;
        };
        match SECTIONS.iter().position(|s| *s == heading) {
            None => errors.push(format!("{file}: unknown section `## {heading}`")),
            Some(pos) if last.is_some_and(|l| pos <= l) => {
                errors.push(format!(
                    "{file}: `## {heading}` is out of order or repeated"
                ));
            }
            Some(pos) => {
                last = Some(pos);
                seen.push(heading);
            }
        }
    }
    let options = (number >= OPTIONS_REQUIRED_FROM).then_some("Considered options");
    for required in REQUIRED.into_iter().chain(options) {
        if !seen.contains(&required) {
            errors.push(format!("{file}: missing `## {required}`"));
        }
    }

    Some((
        number,
        Adr {
            file: file.to_owned(),
            fm,
        },
    ))
}

fn index_table(adrs: &BTreeMap<u16, Adr>) -> String {
    let mut table = String::from("| ADR | Status | Summary |\n|---|---|---|\n");
    for (number, adr) in adrs {
        let status = match adr.fm.status {
            Status::Accepted => "accepted".to_owned(),
            Status::Deprecated => "deprecated".to_owned(),
            Status::Superseded => format!("superseded by {}", adr.fm.superseded_by.join(", ")),
        };
        table += &format!(
            "| [{}]({}) | {status} | {} |\n",
            adr_id(*number),
            adr.file,
            adr.fm.summary
        );
    }
    table
}

/// Every `ADR-NNNN` cited in tracked files outside the ADRs' own front matter.
fn citations() -> Vec<(String, String)> {
    let out = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(root())
        .output()
        .unwrap();
    let mut found = Vec::new();
    for path in String::from_utf8(out.stdout).unwrap().split('\0') {
        let ext = path.rsplit_once('.').map_or("", |(_, e)| e);
        if !CITED_EXTENSIONS.contains(&ext) {
            continue;
        }
        let Ok(text) = fs::read_to_string(root().join(path)) else {
            continue; // deleted in the working tree
        };
        let bytes = text.as_bytes();
        for (at, _) in text.match_indices("ADR-") {
            let digits = bytes.get(at + 4..at + 8).unwrap_or_default();
            if digits.len() == 4
                && digits.iter().all(u8::is_ascii_digit)
                && !bytes.get(at + 8).is_some_and(u8::is_ascii_digit)
            {
                found.push((path.to_owned(), text[at..at + 8].to_owned()));
            }
        }
    }
    found
}

#[test]
fn adrs_follow_the_format() {
    let dir = root().join("docs/adr");
    let mut errors = Vec::new();
    let mut adrs = BTreeMap::new();
    for entry in fs::read_dir(&dir).unwrap() {
        let file = entry.unwrap().file_name().into_string().unwrap();
        if !file.ends_with(".md") || file == "README.md" {
            continue;
        }
        let text = fs::read_to_string(dir.join(&file)).unwrap();
        if let Some((number, adr)) = parse(&file, &text, &mut errors)
            && let Some(other) = adrs.insert(number, adr)
        {
            errors.push(format!("{}: duplicate number {number:04}", other.file));
        }
    }
    let by_id: BTreeMap<String, &Adr> = adrs.iter().map(|(n, a)| (adr_id(*n), a)).collect();

    for (id, adr) in &by_id {
        let fm = &adr.fm;
        match (fm.status, fm.superseded_by.is_empty()) {
            (Status::Superseded, true) => {
                errors.push(format!("{id}: status superseded needs superseded-by"));
            }
            (Status::Accepted | Status::Deprecated, false) => {
                errors.push(format!(
                    "{id}: superseded-by is set, so status must be superseded"
                ));
            }
            _ => {}
        }
        for (links, name, inverse, inverse_name) in BACK_LINKS {
            for target in links(fm) {
                match by_id.get(target) {
                    None => errors.push(format!("{id}: {name} names unknown {target}")),
                    Some(t) if !inverse(&t.fm).contains(id) => errors.push(format!(
                        "{id}: {name} {target}, but {target} lacks `{inverse_name}: [{id}]`"
                    )),
                    Some(_) => {}
                }
            }
        }
        for target in &fm.relates {
            let issue = target
                .strip_prefix('#')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if !issue && !by_id.contains_key(target) {
                errors.push(format!(
                    "{id}: relates entry `{target}` is neither an existing ADR-NNNN nor #NNN"
                ));
            }
        }
    }

    let readme = fs::read_to_string(dir.join("README.md")).unwrap();
    let expected = index_table(&adrs);
    let actual = readme
        .split_once(INDEX_START)
        .and_then(|(_, rest)| rest.split_once(INDEX_END))
        .map(|(table, _)| table);
    if actual != Some(expected.as_str()) {
        errors.push(format!(
            "docs/adr/README.md: index is stale; replace the block between the adr-index markers with:\n{expected}"
        ));
    }

    for (path, cited) in citations() {
        if !by_id.contains_key(&cited) {
            errors.push(format!("{path}: cites missing {cited}"));
        }
    }

    assert!(
        errors.is_empty(),
        "ADR format violations:\n{}",
        errors.join("\n")
    );
}
