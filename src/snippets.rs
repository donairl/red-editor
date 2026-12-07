//! Code snippets expanded by pressing `Tab` immediately after a prefix token.

use crate::highlighter::Language;
use crate::line_ops::{Edit, Range};

struct Snippet {
    prefix: &'static str,
    body: &'static str,
}

const RUST_SNIPPETS: &[Snippet] = &[
    Snippet { prefix: "fn", body: "fn $0() {\n\t\n}" },
    Snippet { prefix: "pubfn", body: "pub fn $0() {\n\t\n}" },
    Snippet { prefix: "test", body: "#[test]\nfn $0() {\n\t\n}" },
    Snippet { prefix: "impl", body: "impl $0 {\n\t\n}" },
    Snippet { prefix: "struct", body: "struct $0 {\n\t\n}" },
    Snippet { prefix: "enum", body: "enum $0 {\n\t\n}" },
    Snippet { prefix: "match", body: "match $0 {\n\t_ => {}\n}" },
    Snippet { prefix: "for", body: "for $0 in  {\n\t\n}" },
    Snippet { prefix: "iflet", body: "if let Some($0) =  {\n\t\n}" },
    Snippet { prefix: "println", body: "println!(\"$0\");" },
];

const HTML_SNIPPETS: &[Snippet] = &[
    Snippet {
        prefix: "html:5",
        body: "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n\t<meta charset=\"UTF-8\">\n\t<title>$0</title>\n</head>\n<body>\n\t\n</body>\n</html>",
    },
    Snippet { prefix: "div", body: "<div>$0</div>" },
    Snippet { prefix: "a", body: "<a href=\"$0\"></a>" },
    Snippet { prefix: "img", body: "<img src=\"$0\" alt=\"\">" },
    Snippet { prefix: "script", body: "<script>\n\t$0\n</script>" },
    Snippet { prefix: "style", body: "<style>\n\t$0\n</style>" },
    Snippet { prefix: "link", body: "<link rel=\"stylesheet\" href=\"$0\">" },
];

const JS_TS_SNIPPETS: &[Snippet] = &[
    Snippet { prefix: "fn", body: "function $0() {\n\t\n}" },
    Snippet { prefix: "afn", body: "async function $0() {\n\t\n}" },
    Snippet { prefix: "clg", body: "console.log($0);" },
    Snippet { prefix: "for", body: "for (let i = 0; i < $0; i++) {\n\t\n}" },
    Snippet { prefix: "if", body: "if ($0) {\n\t\n}" },
    Snippet { prefix: "try", body: "try {\n\t$0\n} catch (err) {\n\t\n}" },
    Snippet { prefix: "imp", body: "import { $0 } from \"\";" },
];

const PYTHON_SNIPPETS: &[Snippet] = &[
    Snippet { prefix: "def", body: "def $0():\n\tpass" },
    Snippet {
        prefix: "class",
        body: "class $0:\n\tdef __init__(self):\n\t\tpass",
    },
    Snippet { prefix: "ifmain", body: "if __name__ == \"__main__\":\n\t$0" },
    Snippet { prefix: "for", body: "for $0 in :\n\tpass" },
    Snippet { prefix: "try", body: "try:\n\t$0\nexcept Exception as e:\n\tpass" },
    Snippet { prefix: "with", body: "with $0 as f:\n\tpass" },
];

const GO_SNIPPETS: &[Snippet] = &[
    Snippet { prefix: "func", body: "func $0() {\n\t\n}" },
    Snippet { prefix: "iferr", body: "if err != nil {\n\treturn $0\n}" },
    Snippet { prefix: "for", body: "for $0 {\n\t\n}" },
    Snippet { prefix: "struct", body: "type $0 struct {\n\t\n}" },
    Snippet { prefix: "main", body: "func main() {\n\t$0\n}" },
];

const C_CPP_SNIPPETS: &[Snippet] = &[
    Snippet {
        prefix: "main",
        body: "int main(int argc, char *argv[]) {\n\t$0\n\treturn 0;\n}",
    },
    Snippet { prefix: "for", body: "for (int i = 0; i < $0; i++) {\n\t\n}" },
    Snippet { prefix: "struct", body: "struct $0 {\n\t\n};" },
    Snippet { prefix: "inc", body: "#include <$0>" },
];

const BASH_SNIPPETS: &[Snippet] = &[
    Snippet {
        prefix: "shebang",
        body: "#!/usr/bin/env bash\nset -euo pipefail\n$0",
    },
    Snippet { prefix: "if", body: "if [ $0 ]; then\n\t\nfi" },
    Snippet { prefix: "for", body: "for $0 in ; do\n\t\ndone" },
    Snippet { prefix: "fn", body: "$0() {\n\t\n}" },
];

const PHP_SNIPPETS: &[Snippet] = &[
    Snippet { prefix: "php", body: "<?php\n$0" },
    Snippet { prefix: "fn", body: "function $0() {\n\t\n}" },
    Snippet { prefix: "class", body: "class $0 {\n\t\n}" },
];

const SQL_SNIPPETS: &[Snippet] = &[
    Snippet { prefix: "sel", body: "SELECT $0 FROM ;" },
    Snippet { prefix: "ins", body: "INSERT INTO $0 () VALUES ();" },
    Snippet { prefix: "upd", body: "UPDATE $0 SET  WHERE ;" },
    Snippet {
        prefix: "crt",
        body: "CREATE TABLE $0 (\n\tid INTEGER PRIMARY KEY\n);",
    },
];

fn snippets_for(language: Language) -> &'static [Snippet] {
    match language {
        Language::Rust => RUST_SNIPPETS,
        Language::Html | Language::Blade | Language::Twig => HTML_SNIPPETS,
        Language::JavaScript | Language::TypeScript => JS_TS_SNIPPETS,
        Language::Python => PYTHON_SNIPPETS,
        Language::Go => GO_SNIPPETS,
        Language::C | Language::Cpp => C_CPP_SNIPPETS,
        Language::Bash => BASH_SNIPPETS,
        Language::Php => PHP_SNIPPETS,
        Language::Sql => SQL_SNIPPETS,
        _ => &[],
    }
}

fn is_prefix_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == ':'
}

/// Expands a snippet prefix ending at the collapsed caret, if one matches for
/// `language`. Returns `None` if a selection is active or no prefix matches.
pub fn expand(text: &str, selection: Range, language: Language, unit: &str) -> Option<Edit> {
    if selection.0 != selection.1 {
        return None;
    }
    let table = snippets_for(language);
    if table.is_empty() {
        return None;
    }

    let chars: Vec<char> = text.chars().collect();
    let caret = selection.0.min(chars.len());
    if caret == 0 {
        return None;
    }

    // Require whitespace, newline, or end-of-text immediately after the caret.
    if let Some(&after) = chars.get(caret)
        && !matches!(after, '\n' | '\r' | ' ' | '\t')
    {
        return None;
    }

    let line_start = chars[..caret]
        .iter()
        .rposition(|&c| c == '\n')
        .map_or(0, |i| i + 1);

    let mut prefix_start = caret;
    while prefix_start > line_start && is_prefix_char(chars[prefix_start - 1]) {
        prefix_start -= 1;
    }
    if prefix_start == caret {
        return None;
    }
    // Require start-of-line or space/tab immediately before the prefix.
    if prefix_start > line_start && !matches!(chars[prefix_start - 1], ' ' | '\t') {
        return None;
    }

    let prefix: String = chars[prefix_start..caret].iter().collect();
    let snippet = table.iter().find(|s| s.prefix == prefix)?;

    let line_indent: String = chars[line_start..prefix_start]
        .iter()
        .take_while(|c| matches!(c, ' ' | '\t'))
        .collect();

    let mut rendered = String::with_capacity(snippet.body.len() + 16);
    for ch in snippet.body.chars() {
        match ch {
            '\t' => rendered.push_str(unit),
            '\n' => {
                rendered.push('\n');
                rendered.push_str(&line_indent);
            }
            _ => rendered.push(ch),
        }
    }

    let (clean, caret_offset) = match rendered.find("$0") {
        Some(byte_at) => {
            let offset = rendered[..byte_at].chars().count();
            let mut s = String::with_capacity(rendered.len() - 2);
            s.push_str(&rendered[..byte_at]);
            s.push_str(&rendered[byte_at + 2..]);
            (s, offset)
        }
        None => {
            let offset = rendered.chars().count();
            (rendered, offset)
        }
    };

    let mut out: String = chars[..prefix_start].iter().collect();
    out.push_str(&clean);
    out.extend(&chars[caret..]);
    let caret_out = prefix_start + caret_offset;
    Some(Edit {
        text: out,
        selection: (caret_out, caret_out),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rust_fn_snippet_expands_with_indent_and_caret() {
        let edit = expand("    fn", (6, 6), Language::Rust, "    ").unwrap();
        assert_eq!(edit.text, "    fn () {\n        \n    }");
        assert_eq!(edit.selection, (7, 7));
    }

    #[test]
    fn test_html_5_snippet_expands_with_title_caret() {
        let edit = expand("html:5", (6, 6), Language::Html, "  ").unwrap();
        assert!(edit.text.starts_with("<!DOCTYPE html>"));
        assert!(edit.text.contains("<title></title>"));
        let title_pos = edit.text.find("<title></title>").unwrap();
        let expected_caret = edit.text[..title_pos].chars().count() + "<title>".len();
        assert_eq!(edit.selection, (expected_caret, expected_caret));
    }

    #[test]
    fn test_does_not_trigger_mid_word_or_with_selection() {
        assert_eq!(expand("myfn", (4, 4), Language::Rust, "    "), None);
        assert_eq!(expand("fn", (0, 2), Language::Rust, "    "), None);
        assert_eq!(expand("fn", (2, 2), Language::PlainText, "    "), None);
        assert_eq!(expand("fn_x", (2, 2), Language::Rust, "    "), None);
    }

    #[test]
    fn test_handles_utf8_before_prefix() {
        let text = "// café\n    println";
        let caret = text.chars().count();
        let edit = expand(text, (caret, caret), Language::Rust, "    ").unwrap();
        assert_eq!(edit.text, "// café\n    println!(\"\");");
        let expected = "// café\n    println!(\"".chars().count();
        assert_eq!(edit.selection, (expected, expected));
    }
}
