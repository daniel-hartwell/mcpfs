use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use crate::catalog_budget::CatalogBudget;
use crate::tree::{DESCRIPTION, Entry, FRONTMATTER, NAME, NAMESPACES, ROOT, Tree, URI};

const USAGE: &str = "Usage: search [--tools] [--resources] [--skills] [--] QUERY\n\
Search names and descriptions for a case-insensitive literal substring.\n\
Print matching paths relative to the mount root.";

const ROW: &str = "#[";

/// Normalize text for case-insensitive matching.
///
/// Lowercasing is context-sensitive for Greek sigma: a word-final sigma becomes
/// the final form, while a standalone capital sigma becomes the regular small
/// sigma. Map the final form back to the regular small sigma, as Unicode default
/// case folding does, so both spellings match.
fn fold_case(text: &str) -> String {
    let lower = text.to_lowercase();
    if lower.contains('\u{03C2}') {
        lower.replace('\u{03C2}', "\u{03C3}")
    } else {
        lower
    }
}

fn attr<'a>(entry: &'a Entry, name: &str) -> Option<&'a str> {
    std::str::from_utf8(entry.attrs.get(name)?).ok()
}

fn write_row(
    script: &mut dyn Write,
    path: &str,
    namespace: &str,
    entry: &Entry,
    budget: &CatalogBudget,
) -> Result<()> {
    let uri = attr(entry, URI);
    let mut name = attr(entry, NAME);
    let mut description = attr(entry, DESCRIPTION);
    let mut displayed = path.rsplit('/').next().unwrap_or(path);
    let frontmatter;
    match namespace {
        "tools" if name.is_none() => return Ok(()),
        "resources" => {
            let Some(uri) = uri else {
                return Ok(());
            };
            name = name.or(Some(uri));
        }
        "skills" => {
            let Some(skill_root) = uri.and_then(|uri| uri.strip_suffix("/SKILL.md")) else {
                return Ok(());
            };
            frontmatter = entry
                .attrs
                .get(FRONTMATTER)
                .map(|json| serde_json::from_slice::<Value>(json))
                .transpose()?;
            let skill = frontmatter.as_ref().unwrap_or(&Value::Null);
            name = skill["name"]
                .as_str()
                .or_else(|| skill_root.rsplit('/').next());
            description = skill["description"].as_str().or(description);
            if let Some((parent, _)) = path.rsplit_once('/') {
                displayed = parent.rsplit('/').next().unwrap_or(parent);
            }
        }
        _ => {}
    }
    let extra = [name.filter(|name| *name != displayed), description];
    // Bound the temporary lowercase strings as well as the serialized index.
    let source_bytes = displayed.len() + extra.iter().flatten().map(|v| v.len()).sum::<usize>();
    ensure!(
        source_bytes <= budget.remaining(),
        "catalog exceeds mount byte limit"
    );
    let mut searchable = fold_case(displayed);
    for value in extra.into_iter().flatten() {
        searchable.push('\0');
        searchable.push_str(&fold_case(value));
    }
    script.write_all(b"#")?;
    serde_json::to_writer(&mut *script, &(path, searchable))?;
    script.write_all(b"\n")?;
    Ok(())
}

/// Generate one executable with a catalog snapshot in shell comments after exec.
pub(crate) fn script(executable: &Path, tree: &Tree, budget: &CatalogBudget) -> Result<Vec<u8>> {
    crate::tool::quoted_len(
        executable.as_os_str().as_encoded_bytes(),
        budget.remaining(),
    )
    .context("catalog exceeds mount byte limit")?;
    let mut header = b"#!/bin/bash\n# Search mounted MCP names and descriptions. Run with --help for usage.\nexec ".to_vec();
    crate::tool::shell_word(&mut header, executable.as_os_str().as_encoded_bytes());
    header.extend_from_slice(b" search \"$0\" \"$@\"\n\n# Catalog snapshot\n");
    budget.write_bytes(|out| {
        out.write_all(&header)?;
        let root = tree.node(ROOT).context("missing mount root")?;
        for namespace in NAMESPACES {
            let Some(dir) = root.child(namespace).and_then(|ino| tree.node(ino)) else {
                continue;
            };
            let mut path = namespace.to_owned();
            // Reuse the path buffer, even when the catalog contains deep hierarchies.
            let mut stack = vec![(path.len(), dir.children.iter())];
            while let Some((prefix, children)) = stack.last_mut() {
                let Some((name, ino)) = children.next() else {
                    stack.pop();
                    continue;
                };
                let node = tree.node(*ino).context("missing catalog node")?;
                path.truncate(*prefix);
                path.push('/');
                path.push_str(name);
                write_row(out, &path, namespace, &node.entry, budget)?;
                if !node.children.is_empty() {
                    stack.push((path.len(), node.children.iter()));
                }
            }
        }
        Ok(())
    })
}

pub fn run(script: &Path, args: &[OsString]) -> Result<bool> {
    let mut scopes = [false; NAMESPACES.len()];
    let mut query = None;
    let mut options = true;
    for arg in args {
        let arg = arg.to_str().context("search arguments must be UTF-8")?;
        if options {
            match arg {
                "-h" | "--help" => {
                    println!("{USAGE}");
                    return Ok(true);
                }
                "--" => {
                    options = false;
                    continue;
                }
                _ => {}
            }
            if let Some(flag) = arg.strip_prefix("--")
                && let Some(scope) = NAMESPACES.iter().position(|name| *name == flag)
            {
                scopes[scope] = true;
                continue;
            }
            if arg.starts_with('-') {
                bail!("unknown search option {arg}\n{USAGE}");
            }
        }
        ensure!(query.replace(arg).is_none(), "{USAGE}");
    }
    let query = query.filter(|query| !query.is_empty()).context(USAGE)?;
    let query = fold_case(query);
    let mut catalog = BufReader::new(File::open(script).context("opening mounted search script")?);
    let mut out = BufWriter::new(io::stdout().lock());
    if !scopes.contains(&true) {
        scopes.fill(true);
    }
    let mut line = String::new();
    while catalog.read_line(&mut line)? != 0 {
        if line.starts_with(ROW) {
            let (path, searchable): (String, String) =
                serde_json::from_str(&line[1..]).context("invalid mounted search catalog")?;
            let namespace = path.split('/').next().unwrap_or_default();
            if NAMESPACES
                .iter()
                .zip(scopes)
                .any(|(name, enabled)| *name == namespace && enabled)
                && searchable.contains(&query)
            {
                writeln!(out, "{path}")?;
            }
        }
        line.clear();
    }
    out.flush()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::fold_case;

    #[test]
    fn greek_sigma_forms_fold_to_the_same_text() {
        for text in ["\u{03A3}", "\u{03C3}", "\u{03C2}"] {
            assert_eq!(fold_case(text), "\u{03C3}", "{text}");
        }
        let indexed = fold_case("\u{039F}\u{03A3} status");
        assert_eq!(indexed, fold_case("\u{03BF}\u{03C2} STATUS"));
        assert!(indexed.contains(&fold_case("\u{03A3}")));
        assert!(indexed.contains(&fold_case("\u{03C3}")));
    }

    #[test]
    fn ascii_and_other_letters_keep_lowercase_matching() {
        assert_eq!(fold_case("STATUS"), "status");
        assert_eq!(fold_case("\u{00C4}rger"), "\u{00E4}rger");
        assert_eq!(fold_case("missing"), "missing");
    }
}
