//! Lightweight Mojo import scanner.
//!
//! Mojo has no parser available as a Rust crate, so this scans source lines for
//! `import` / `from ... import` statements and emits `NormalizedImport`s with
//! the same shape as the Python extractor. Mojo packages are directories with
//! an `__init__.mojo` (or `__init__.🔥`), mirroring Python's layout.

use std::path::{Path, PathBuf};

use ruff_text_size::TextSize;

use crate::dependencies::import::NormalizedImport;
use crate::filesystem;

pub const MOJO_EXTENSIONS: [&str; 2] = ["mojo", "🔥"];

pub fn is_mojo_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| MOJO_EXTENSIONS.contains(&ext))
}

fn is_package_init(path: &Path) -> bool {
    path.file_stem().and_then(|s| s.to_str()) == Some("__init__")
}

/// Join the (package) module path with a relative import of `level` dots.
/// Returns `None` if the import reaches outside the source root.
fn resolve_relative(
    file_mod_path: Option<&str>,
    is_package: bool,
    level: usize,
    module: &str,
) -> Option<String> {
    let mod_path = file_mod_path.filter(|p| !p.is_empty() && *p != ".")?;
    let strip = if is_package { level - 1 } else { level };
    let parts: Vec<&str> = mod_path.split('.').collect();
    if strip > parts.len() {
        return None;
    }
    let mut base: Vec<&str> = parts[..parts.len() - strip].to_vec();
    if !module.is_empty() {
        base.push(module);
    }
    if base.is_empty() {
        None
    } else {
        Some(base.join("."))
    }
}

/// Strip a trailing `# comment` (Mojo has no `#` inside identifiers).
fn strip_comment(line: &str) -> &str {
    line.split('#').next().unwrap_or("")
}

fn parse_name_list(list: &str) -> Vec<(String, Option<String>)> {
    list.split(',')
        .map(|item| item.trim().trim_matches(|c| c == '(' || c == ')').trim())
        .filter(|item| !item.is_empty())
        .map(|item| {
            let mut parts = item.split_whitespace();
            let name = parts.next().unwrap_or_default().to_string();
            let alias = match (parts.next(), parts.next()) {
                (Some("as"), Some(alias)) => Some(alias.to_string()),
                _ => None,
            };
            (name, alias)
        })
        .collect()
}

pub fn get_mojo_imports<P: AsRef<Path>>(
    source_roots: &[PathBuf],
    file_path: P,
    contents: &str,
) -> Vec<NormalizedImport> {
    get_mojo_imports_with_aliases(
        source_roots,
        file_path,
        contents,
        &crate::filesystem::PackageAliases::new(),
    )
}

pub fn get_mojo_imports_with_aliases<P: AsRef<Path>>(
    source_roots: &[PathBuf],
    file_path: P,
    contents: &str,
    aliases: &crate::filesystem::PackageAliases,
) -> Vec<NormalizedImport> {
    let file_path = file_path.as_ref();
    let is_package = is_package_init(file_path);
    let file_mod_path =
        filesystem::file_to_module_path_with_aliases(source_roots, file_path, aliases).ok();

    let mut imports = vec![];
    let mut offset: usize = 0;
    let mut lines = contents.split_inclusive('\n').peekable();
    let mut in_docstring = false;

    while let Some(raw) = lines.next() {
        let line_start = offset;
        offset += raw.len();
        let trimmed_start = raw.trim_start();
        let indent = raw.len() - trimmed_start.len();

        // Skip triple-quoted docstrings/strings.
        let quotes = trimmed_start.matches("\"\"\"").count();
        if in_docstring {
            if quotes % 2 == 1 {
                in_docstring = false;
            }
            continue;
        }
        if quotes % 2 == 1 {
            in_docstring = true;
            continue;
        }

        let mut stmt = strip_comment(trimmed_start).trim().to_string();
        let is_import = stmt.starts_with("import ") || stmt.starts_with("from ");
        if !is_import {
            continue;
        }
        // Join parenthesized continuations: `from a import (\n x,\n y\n)`.
        if stmt.contains('(') && !stmt.contains(')') {
            for next in lines.by_ref() {
                offset += next.len();
                stmt.push(' ');
                stmt.push_str(strip_comment(next).trim());
                if next.contains(')') {
                    break;
                }
            }
        }

        let import_offset = TextSize::try_from(line_start + indent).unwrap_or_default();
        let is_global_scope = indent == 0;

        if let Some(rest) = stmt.strip_prefix("import ") {
            for (name, alias) in parse_name_list(rest) {
                imports.push(NormalizedImport {
                    module_path: name,
                    alias_path: alias,
                    alias_offset: import_offset,
                    import_offset,
                    is_absolute: true,
                    is_global_scope,
                });
            }
        } else if let Some(rest) = stmt.strip_prefix("from ") {
            let Some((module, names)) = rest.split_once(" import ") else {
                continue;
            };
            let module = module.trim();
            let level = module.chars().take_while(|c| *c == '.').count();
            let module_name = &module[level..];
            let base = if level == 0 {
                Some(module_name.to_string())
            } else {
                resolve_relative(file_mod_path.as_deref(), is_package, level, module_name)
            };
            let Some(base) = base else { continue };
            for (name, alias) in parse_name_list(names) {
                imports.push(NormalizedImport {
                    module_path: format!("{base}.{name}"),
                    alias_path: Some(alias.unwrap_or(name)),
                    alias_offset: import_offset,
                    import_offset,
                    is_absolute: level == 0,
                    is_global_scope,
                });
            }
        }
    }
    imports
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(imports: &[NormalizedImport]) -> Vec<&str> {
        imports.iter().map(|i| i.module_path.as_str()).collect()
    }

    #[test]
    fn absolute_and_from_imports() {
        let src = "import otel.trace as t\nfrom otel.metrics import (\n    Counter,\n    Gauge as G,\n)\n";
        let roots = vec![PathBuf::from("/root")];
        let out = get_mojo_imports(&roots, "/root/app/main.mojo", src);
        assert_eq!(
            paths(&out),
            ["otel.trace", "otel.metrics.Counter", "otel.metrics.Gauge"]
        );
        assert_eq!(out[2].alias_path.as_deref(), Some("G"));
    }

    #[test]
    fn relative_imports() {
        let roots = vec![PathBuf::from("/root")];
        let out = get_mojo_imports(
            &roots,
            "/root/pkg/sub/mod.mojo",
            "from .sibling import X\nfrom ..util import Y\n",
        );
        assert_eq!(paths(&out), ["pkg.sub.sibling.X", "pkg.util.Y"]);
        let out = get_mojo_imports(&roots, "/root/pkg/__init__.mojo", "from .a import Z\n");
        assert_eq!(paths(&out), ["pkg.a.Z"]);
    }

    #[test]
    fn skips_comments_docstrings_and_marks_scope() {
        let src = "# import nope\n\"\"\"\nimport nope2\n\"\"\"\nfn f():\n    import inner\n";
        let roots = vec![PathBuf::from("/root")];
        let out = get_mojo_imports(&roots, "/root/a.mojo", src);
        assert_eq!(paths(&out), ["inner"]);
        assert!(!out[0].is_global_scope);
    }

    #[test]
    fn recognizes_extensions() {
        assert!(is_mojo_path(Path::new("a.mojo")));
        assert!(is_mojo_path(Path::new("a.🔥")));
        assert!(!is_mojo_path(Path::new("a.py")));
    }
}
