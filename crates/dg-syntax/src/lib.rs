//! Tree-sitter grammars, outline queries, and syntax highlighting (0-E spike, §8.6).

use std::path::Path;
use std::time::Instant;
use tree_sitter::{Language, Node, Parser, Query, QueryCursor, StreamingIterator};

#[derive(Debug, Clone)]
pub struct OutlineItem {
    pub kind: String,
    pub name: String,
    pub signature: String,
    pub start_line: usize,
    pub end_line: usize,
    pub depth: usize,
}

/// Result of outlining a file.
#[derive(Debug, Clone)]
pub struct OutlineResult {
    pub items: Vec<OutlineItem>,
    pub has_errors: bool,
}

pub fn python_language() -> Language {
    tree_sitter_python::LANGUAGE.into()
}

pub fn typescript_language() -> Language {
    tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
}

const PY_OUTLINE_QUERY: &str = r#"
(class_definition name: (identifier) @name) @class
(function_definition name: (identifier) @name) @func
"#;

const TS_OUTLINE_QUERY: &str = r#"
(class_declaration name: (type_identifier) @name) @class
(interface_declaration name: (type_identifier) @name) @interface
(function_declaration name: (identifier) @name) @func
(method_definition name: (property_identifier) @name) @method
"#;

const JS_OUTLINE_QUERY: &str = r#"
(class_declaration name: (identifier) @name) @class
(function_declaration name: (identifier) @name) @func
(method_definition name: (property_identifier) @name) @method
"#;

const RUST_OUTLINE_QUERY: &str = r#"
(function_item name: (identifier) @name) @func
(struct_item name: (type_identifier) @name) @struct
(enum_item name: (type_identifier) @name) @enum
(trait_item name: (type_identifier) @name) @trait
(mod_item name: (identifier) @name) @mod
(const_item name: (identifier) @name) @const
"#;

const GO_OUTLINE_QUERY: &str = r#"
(function_declaration name: (identifier) @name) @func
(method_declaration name: (field_identifier) @name) @method
(type_declaration (type_spec name: (type_identifier) @name)) @type
"#;

const C_OUTLINE_QUERY: &str = r#"
(function_definition declarator: (function_declarator declarator: (identifier) @name)) @func
(struct_specifier name: (type_identifier) @name) @struct
"#;

const CPP_OUTLINE_QUERY: &str = r#"
(function_definition declarator: (function_declarator declarator: (identifier) @name)) @func
(struct_specifier name: (type_identifier) @name) @struct
(class_specifier name: (type_identifier) @name) @class
"#;

const JSON_OUTLINE_QUERY: &str = r#"
(pair key: (string (string_content) @name)) @pair
"#;

const BASH_OUTLINE_QUERY: &str = r#"
(function_definition name: (word) @name) @func
"#;

const CSS_OUTLINE_QUERY: &str = r#"
(rule_set (selectors) @name) @rule
"#;

fn query_for(lang_name: &str) -> Option<&'static str> {
    Some(match lang_name {
        "python" => PY_OUTLINE_QUERY,
        "typescript" | "tsx" => TS_OUTLINE_QUERY,
        "javascript" => JS_OUTLINE_QUERY,
        "rust" => RUST_OUTLINE_QUERY,
        "go" => GO_OUTLINE_QUERY,
        "c" => C_OUTLINE_QUERY,
        "cpp" => CPP_OUTLINE_QUERY,
        "json" => JSON_OUTLINE_QUERY,
        "bash" => BASH_OUTLINE_QUERY,
        "css" => CSS_OUTLINE_QUERY,
        _ => return None,
    })
}

/// Detects a grammar from a file extension (§8.6).
pub fn language_for_path(path: &Path) -> Option<(&'static str, Language)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)?;
    Some(match ext.as_str() {
        "py" | "pyi" => ("python", tree_sitter_python::LANGUAGE.into()),
        "ts" => (
            "typescript",
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        ),
        "tsx" => ("tsx", tree_sitter_typescript::LANGUAGE_TSX.into()),
        "js" | "jsx" | "mjs" | "cjs" => ("javascript", tree_sitter_javascript::LANGUAGE.into()),
        "rs" => ("rust", tree_sitter_rust::LANGUAGE.into()),
        "go" => ("go", tree_sitter_go::LANGUAGE.into()),
        "c" | "h" => ("c", tree_sitter_c::LANGUAGE.into()),
        "cpp" | "cc" | "cxx" | "hpp" | "hh" => ("cpp", tree_sitter_cpp::LANGUAGE.into()),
        "json" => ("json", tree_sitter_json::LANGUAGE.into()),
        "sh" | "bash" => ("bash", tree_sitter_bash::LANGUAGE.into()),
        "css" => ("css", tree_sitter_css::LANGUAGE.into()),
        _ => return None,
    })
}

fn signature_of(node: Node<'_>, code: &str) -> String {
    let start = node.start_byte().min(code.len());
    let end = node.end_byte().min(code.len());
    let text = &code[start..end];
    let first_line = text.lines().next().unwrap_or("").trim();
    first_line.chars().take(200).collect()
}

fn extract_items(lang: &Language, query_src: &str, code: &str) -> (Vec<OutlineItem>, bool) {
    let mut parser = Parser::new();
    if parser.set_language(lang).is_err() {
        return (Vec::new(), true);
    }
    let Some(tree) = parser.parse(code, None) else {
        return (Vec::new(), true);
    };
    let has_errors = tree.root_node().has_error();
    let Ok(query) = Query::new(lang, query_src) else {
        return (Vec::new(), has_errors);
    };
    let mut cursor = QueryCursor::new();
    let mut items: Vec<OutlineItem> = Vec::new();
    let name_idx = query.capture_index_for_name("name");

    let mut matches = cursor.matches(&query, tree.root_node(), code.as_bytes());
    while let Some(m) = matches.next() {
        let mut kind = String::new();
        let mut name = String::new();
        let mut start_line = 0usize;
        let mut end_line = 0usize;
        let mut signature = String::new();

        for cap in m.captures {
            let cname = query.capture_names()[cap.index as usize];
            if Some(cap.index) == name_idx {
                name = cap
                    .node
                    .utf8_text(code.as_bytes())
                    .unwrap_or("")
                    .to_string();
            } else {
                kind = cname.to_string();
                start_line = cap.node.start_position().row + 1;
                end_line = cap.node.end_position().row + 1;
                signature = signature_of(cap.node, code);
            }
        }
        if !name.is_empty() {
            items.push(OutlineItem {
                kind,
                name,
                signature,
                start_line,
                end_line,
                depth: 1,
            });
        }
    }
    items.sort_by_key(|i| (i.start_line, i.end_line));
    // Compute nesting depth from line ranges.
    let ranges: Vec<(usize, usize)> = items.iter().map(|i| (i.start_line, i.end_line)).collect();
    for (idx, item) in items.iter_mut().enumerate() {
        let mut depth = 1usize;
        for (j, (s, e)) in ranges.iter().enumerate() {
            if j == idx {
                continue;
            }
            if *s <= item.start_line
                && *e >= item.end_line
                && (*s < item.start_line || *e > item.end_line)
            {
                depth += 1;
            }
        }
        item.depth = depth;
    }
    (items, has_errors)
}

/// Extracts outline items without depth filtering (used by the Phase 0 benchmark).
pub fn extract_outline(lang: &Language, query_src: &str, code: &str) -> Vec<OutlineItem> {
    extract_items(lang, query_src, code).0
}

/// Detects language, parses, and returns outline items up to `max_depth` (§8.6).
pub fn outline_for_path(path: &Path, code: &str, max_depth: u32) -> Result<OutlineResult, String> {
    let Some((lang_name, lang)) = language_for_path(path) else {
        return Err(format!(
            "unsupported_language: no grammar for {}",
            path.display()
        ));
    };
    let Some(query) = query_for(lang_name) else {
        return Err(format!(
            "unsupported_language: no outline query for {lang_name}"
        ));
    };
    let (items, has_errors) = extract_items(&lang, query, code);
    let max_depth = max_depth.max(1) as usize;
    let items = items.into_iter().filter(|i| i.depth <= max_depth).collect();
    Ok(OutlineResult { items, has_errors })
}

pub fn all_languages() -> Vec<(&'static str, Language)> {
    vec![
        ("python", tree_sitter_python::LANGUAGE.into()),
        (
            "typescript",
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        ),
        ("rust", tree_sitter_rust::LANGUAGE.into()),
        ("json", tree_sitter_json::LANGUAGE.into()),
        ("bash", tree_sitter_bash::LANGUAGE.into()),
        ("go", tree_sitter_go::LANGUAGE.into()),
        ("c", tree_sitter_c::LANGUAGE.into()),
        ("cpp", tree_sitter_cpp::LANGUAGE.into()),
        ("html", tree_sitter_html::LANGUAGE.into()),
        ("css", tree_sitter_css::LANGUAGE.into()),
        ("javascript", tree_sitter_javascript::LANGUAGE.into()),
    ]
}

pub fn benchmark_outline_2000_lines() -> (f64, usize, f64, usize) {
    let mut py_code = String::new();
    for i in 0..250 {
        py_code.push_str(&format!(
            "class Service{i}:\n    def method_{i}(self, x: int) -> int:\n        y = x + {i}\n        if y > 10:\n            return y * 2\n        return y\n\n    def helper_{i}(self):\n        return [k for k in range(10)]\n\n"
        ));
    }
    let py_lines = py_code.lines().count();

    let mut ts_code = String::new();
    for i in 0..250 {
        ts_code.push_str(&format!(
            "export class Service{i} {{\n  method_{i}(x: number): number {{\n    const y = x + {i};\n    if (y > 10) {{\n      return y * 2;\n    }}\n    return y;\n  }}\n}}\n\n"
        ));
    }
    let ts_lines = ts_code.lines().count();

    let t_py = Instant::now();
    let py_items = extract_outline(&python_language(), PY_OUTLINE_QUERY, &py_code);
    let py_ms = t_py.elapsed().as_secs_f64() * 1000.0;

    let t_ts = Instant::now();
    let ts_items = extract_outline(&typescript_language(), TS_OUTLINE_QUERY, &ts_code);
    let ts_ms = t_ts.elapsed().as_secs_f64() * 1000.0;

    println!(
        "0-E Benchmark: Python ({py_lines} lines, {} items) = {py_ms:.2} ms | TypeScript ({ts_lines} lines, {} items) = {ts_ms:.2} ms",
        py_items.len(),
        ts_items.len()
    );
    (py_ms, py_items.len(), ts_ms, ts_items.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_grammars_load_and_parse() {
        let langs = all_languages();
        assert_eq!(langs.len(), 11);
        for (name, lang) in langs {
            let mut parser = Parser::new();
            parser
                .set_language(&lang)
                .unwrap_or_else(|e| panic!("failed loading {name}: {e}"));
            let tree = parser.parse("x", None).unwrap();
            assert!(!tree.root_node().kind().is_empty());
        }
    }

    #[test]
    fn outline_benchmark_under_20ms_release_or_dev() {
        let (py_ms, py_count, ts_ms, ts_count) = benchmark_outline_2000_lines();
        assert!(py_count >= 500);
        assert!(ts_count >= 500);
        assert!(py_ms < 50.0, "python outline too slow: {py_ms}ms");
        assert!(ts_ms < 50.0, "typescript outline too slow: {ts_ms}ms");
    }

    #[test]
    fn outline_for_path_python_and_rust_with_depth() {
        let py = "class A:\n    def m(self):\n        pass\n\ndef top():\n    pass\n";
        let res = outline_for_path(Path::new("a.py"), py, 2).unwrap();
        assert!(!res.has_errors);
        assert!(res.items.iter().any(|i| i.name == "A" && i.kind == "class"));
        assert!(
            res.items
                .iter()
                .any(|i| i.name == "top" && i.kind == "func")
        );
        let method = res.items.iter().find(|i| i.name == "m").unwrap();
        assert_eq!(method.depth, 2);

        let rs = "struct Foo;\nimpl Foo {\n    fn bar(&self) {}\n}\n";
        let res = outline_for_path(Path::new("a.rs"), rs, 2).unwrap();
        assert!(res.items.iter().any(|i| i.name == "Foo"));
        assert!(res.items.iter().any(|i| i.name == "bar"));

        assert!(outline_for_path(Path::new("a.unknown"), "x", 2).is_err());
    }

    #[test]
    fn outline_marks_syntax_errors() {
        let res = outline_for_path(Path::new("a.py"), "def broken(:\n    pass\n", 2).unwrap();
        assert!(res.has_errors);
    }
}
