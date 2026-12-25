//! `cargo xtask i18n [--missing <code>]`: how much of the interface each language translates.
//!
//! The interface's strings are the `tl!("…")` literals of `crates/ui-egui/src` outside test
//! modules (the scan `i18n::tests::every_tl_literal_is_translated` makes); a language covers one
//! when its catalogue (`crates/ui-egui/src/i18n/<code>.tsv`) has a plain entry (empty context)
//! with a translation. Prints one row per catalogue, least covered first; `--missing de` lists
//! what German still lacks. Read-only: the catalogues are never written.

use std::collections::BTreeSet;
use std::path::Path;

/// Theme names shown as they are in every language (as the translation test keeps them).
const KEEP_AS_IS: &[&str] = &["Midnight", "Anthracite", "Slate", "Pearl", "Aubergine", "Ocean"];

/// `text` without its `#[cfg(test)] mod … { … }` blocks.
fn without_test_modules(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("#[cfg(test)]\nmod ") {
        out.push_str(&rest[..at]);
        let after = &rest[at..];
        let Some(open) = after.find('{') else { return out };
        let mut depth = 0usize;
        let mut end = after.len();
        for (i, c) in after[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = open + i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Every `tl!("…")` literal under `dir`.
fn literals(dir: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("lib.rs") {
                let text = std::fs::read_to_string(&path).unwrap_or_default().replace("\r\n", "\n");
                let code = without_test_modules(&text);
                let mut rest = code.as_str();
                while let Some(at) = rest.find("tl!(\"") {
                    rest = &rest[at + 5..];
                    let bytes = rest.as_bytes();
                    let mut end = 0;
                    while end < bytes.len() && !(bytes[end] == b'"' && (end == 0 || bytes[end - 1] != b'\\')) {
                        end += 1;
                    }
                    let lit = rest.get(..end).unwrap_or("").replace("\\\"", "\"");
                    if rest.get(end + 1..end + 2) == Some(")") && !KEEP_AS_IS.contains(&lit.as_str()) {
                        out.insert(lit);
                    }
                }
            }
        }
    }
    out
}

/// A catalogue column with its escapes (`\n`, `\t`, `\\`) undone.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(o) => out.push(o),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The English strings `tsv` translates plainly (empty context, non-empty translation).
fn translated(tsv: &str) -> BTreeSet<String> {
    tsv.lines()
        .filter(|l| !l.trim_start().starts_with('#') && !l.trim().is_empty())
        .filter_map(|l| {
            let mut cols = l.splitn(3, '\t');
            let (ctx, src, tr) = (cols.next()?, cols.next()?, cols.next()?);
            (ctx.is_empty() && !tr.trim().is_empty()).then(|| unescape(src))
        })
        .collect()
}

pub fn run(root: &Path, args: &[&str]) -> Result<(), String> {
    let src = root.join("crates/ui-egui/src");
    let all = literals(&src);
    if all.len() < 100 {
        return Err(format!("found only {} tl! strings under {}", all.len(), src.display()));
    }
    let mut catalogs: Vec<(String, BTreeSet<String>)> = std::fs::read_dir(src.join("i18n"))
        .map_err(|e| format!("reading the catalogues: {e}"))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "tsv"))
        .filter_map(|p| Some((p.file_stem()?.to_string_lossy().into_owned(), translated(&std::fs::read_to_string(&p).ok()?))))
        .collect();
    if let Some(i) = args.iter().position(|a| *a == "--missing") {
        let code = args.get(i + 1).ok_or("--missing needs a language code (e.g. de)")?;
        let (_, have) = catalogs.iter().find(|(c, _)| c == code).ok_or_else(|| format!("no catalogue `{code}.tsv`"))?;
        for s in all.iter().filter(|s| !have.contains(*s)) {
            println!("{}", s.replace('\n', "\\n"));
        }
        return Ok(());
    }
    let covered = |have: &BTreeSet<String>| all.iter().filter(|s| have.contains(*s)).count();
    catalogs.sort_by_key(|(c, have)| (covered(have), c.clone()));
    println!("{} interface strings (tl! literals in crates/ui-egui/src)\n", all.len());
    println!("| Language | Translated | % |\n|---|---:|---:|");
    for (code, have) in &catalogs {
        let n = covered(have);
        println!("| {code} | {n} / {} | {:.1} |", all.len(), 100.0 * n as f64 / all.len() as f64);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_lines_and_test_modules() {
        let tsv = "# header\n\n\tOpen\tÖffnen\n@file.save\tSave\tSichern\n\tLine\\nTwo\tZeile\n\tEmpty\t \n";
        let t = translated(tsv);
        assert!(t.contains("Open") && t.contains("Line\nTwo"));
        assert!(!t.contains("Save") && !t.contains("Empty"));
        let code = "fn a() { tl!(\"Kept\"); }\n#[cfg(test)]\nmod tests { fn b() { tl!(\"Gone\"); } }\nfn c() {}";
        let stripped = without_test_modules(code);
        assert!(stripped.contains("Kept") && !stripped.contains("Gone") && stripped.contains("fn c"));
    }
}
