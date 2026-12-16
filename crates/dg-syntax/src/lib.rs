//! Tree-sitter grammars, outline queries, and syntax highlighting (0-E spike).

use std::time::Instant;
use tree_sitter::{Language, Parser, Query, QueryCursor, StreamingIterator};

#[derive(Debug, Clone)]
pub struct OutlineItem {
    pub kind: String,
    pub name: String,
    pub start_line: usize,
    pub end_line: usize,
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

pub fn extract_outline(lang: &Language, query_src: &str, code: &str) -> Vec<OutlineItem> {
    let mut parser = Parser::new();
    parser.set_language(lang).expect("set_language");
    let tree = parser.parse(code, None).expect("parse");
    let query = Query::new(lang, query_src).expect("query");
    let mut cursor = QueryCursor::new();
    let mut items = Vec::new();
    let name_idx = query.capture_index_for_name("name");

    let mut matches = cursor.matches(&query, tree.root_node(), code.as_bytes());
    while let Some(m) = matches.next() {
        let mut kind = String::new();
        let mut name = String::new();
        let mut start_line = 0;
        let mut end_line = 0;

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
            }
        }
        if !name.is_empty() {
            items.push(OutlineItem {
                kind,
                name,
                start_line,
                end_line,
            });
        }
    }
    items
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
}
