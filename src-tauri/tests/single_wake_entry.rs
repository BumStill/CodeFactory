// SPDX-License-Identifier: Apache-2.0
//! M322: only the typed wake entry may create or rearm a scheduled wake.

use std::path::Path;

fn scan(dir: &Path, entry: &Path, offenders: &mut Vec<String>) {
    for item in std::fs::read_dir(dir).expect("read source directory") {
        let path = item.expect("source entry").path();
        if path.is_dir() {
            scan(&path, entry, offenders);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") && path != entry {
            let source = std::fs::read_to_string(&path).expect("read source");
            let lines: Vec<_> = source.lines().collect();
            for (index, line) in lines.iter().enumerate() {
                let first = line.to_ascii_lowercase();
                if !first.contains("insert") && !first.contains("update") {
                    continue;
                }
                let sql = lines[index..lines.len().min(index + 8)].join(" ");
                let sql = sql.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
                let sql = sql.split(['"', ';']).find(|part| {
                    part.split_whitespace().next().is_some_and(|word| matches!(word, "insert" | "update"))
                }).unwrap_or_default();
                let words: Vec<_> = sql.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_').filter(|word| !word.is_empty()).collect();
                let insert = words.first() == Some(&"insert")
                    && words.windows(2).any(|pair| pair == ["into", "wakeup_schedules"]);
                let rearm = words.starts_with(&["update", "wakeup_schedules", "set"])
                    && words.split(|word| *word == "where").next().is_some_and(|set| {
                        set.windows(2).any(|pair| pair == ["status", "pending"])
                    });
                if insert || rearm {
                    offenders.push(format!("{}:{}", path.display(), index + 1));
                }
            }
        }
    }
}

#[test]
fn scheduled_wakes_have_one_source_entry() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut offenders = Vec::new();
    scan(&root, &root.join("agent/wake.rs"), &mut offenders);
    offenders.sort();
    assert!(offenders.is_empty(), "{} possible wake writes outside the entry:\n{}", offenders.len(), offenders.join("\n"));
}
