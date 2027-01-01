//! Source formatter for Mesh.
//!
//! Works line by line but never looks inside strings or comments. It
//! normalizes indentation to four spaces per block (derived from the
//! original indentation), trims trailing whitespace, collapses runs of blank
//! lines, puts one space after commas and around binary operators, and
//! leaves everything else as written. It does not change how a line is
//! tokenized, so formatting never changes what a program means, and
//! formatting already-formatted code changes nothing.

/// Split a line into its code part and trailing comment (`#` or `//`).
/// Returns the byte index where the comment starts, if any.
fn comment_start(line: &str) -> Option<usize> {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => i = skip_string(b, i),
            b'#' => return Some(i),
            b'/' if i + 1 < b.len() && b[i + 1] == b'/' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn skip_string(b: &[u8], start: usize) -> usize {
    let quote = b[start];
    let mut i = start + 1;
    while i < b.len() {
        if b[i] == b'\\' {
            i += 2;
        } else if b[i] == quote {
            return i + 1;
        } else {
            i += 1;
        }
    }
    b.len()
}

/// Net change in bracket depth over a code fragment.
fn bracket_delta(code: &str) -> i32 {
    let b = code.as_bytes();
    let mut d = 0;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => i = skip_string(b, i),
            b'(' | b'[' | b'{' => {
                d += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                d -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    d
}

/// Fix spacing inside one line of code (no comment, already trimmed).
fn space_code(code: &str) -> String {
    let b = code.as_bytes();
    let mut out = String::with_capacity(code.len() + 8);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match c {
            b'"' | b'\'' => {
                let end = skip_string(b, i);
                out.push_str(&code[i..end]);
                i = end;
            }
            b',' => {
                while out.ends_with(' ') {
                    out.pop();
                }
                out.push(',');
                i += 1;
                while i < b.len() && b[i] == b' ' {
                    i += 1;
                }
                if i < b.len() && b[i] != b')' && b[i] != b']' && b[i] != b'}' {
                    out.push(' ');
                }
            }
            b'=' | b'<' | b'>' | b'!' | b'+' | b'-' => {
                // Find the operator this character starts, if it is a binary one.
                let rest = &code[i..];
                let op_len = if rest.starts_with("->") || rest.starts_with("-=") || rest.starts_with("+=") {
                    2
                } else if c == b'-' || c == b'+' {
                    // `-` and `+` may be unary; only `+` between operands is spaced.
                    if c == b'+' && binary_context(&out) { 1 } else { 0 }
                } else if c == b'!' && !rest.starts_with("!=") {
                    0
                } else {
                    rest.bytes().take_while(|x| matches!(x, b'=' | b'<' | b'>' | b'!')).count()
                };
                if op_len == 0 {
                    out.push(c as char);
                    i += 1;
                    continue;
                }
                while out.ends_with(' ') {
                    out.pop();
                }
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&rest[..op_len]);
                i += op_len;
                while i < b.len() && b[i] == b' ' {
                    i += 1;
                }
                if i < b.len() {
                    out.push(' ');
                }
            }
            b' ' => {
                // Collapse runs of spaces inside the line.
                if !out.ends_with(' ') {
                    out.push(' ');
                }
                i += 1;
            }
            _ => {
                let ch = code[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

/// True when the text before an operator ends in something that can be a left operand.
fn binary_context(before: &str) -> bool {
    match before.trim_end().chars().last() {
        Some(ch) => ch.is_alphanumeric() || ch == '_' || ch == ')' || ch == ']' || ch == '"' || ch == '\'',
        None => false,
    }
}

pub fn format_source(src: &str) -> String {
    let mut out = String::new();
    // (original width, new depth) for each open block
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
    let mut bracket_depth: i32 = 0;
    // original and new indentation of the line that opened the current bracket group
    let mut bracket_open: (usize, usize) = (0, 0);
    let mut prev_blank = true;

    for raw in src.replace("\r\n", "\n").split('\n') {
        let expanded = raw.replace('\t', "    ");
        let trimmed = expanded.trim();
        if trimmed.is_empty() {
            if !prev_blank {
                out.push('\n');
            }
            prev_blank = true;
            continue;
        }
        prev_blank = false;
        let width = expanded.len() - expanded.trim_start().len();

        let new_indent = if bracket_depth > 0 {
            // Continuation of a bracketed expression: keep its shape relative to the opener.
            (bracket_open.1 * 4 + width.saturating_sub(bracket_open.0)) / 1
        } else {
            while stack.len() > 1 && stack.last().unwrap().0 > width {
                stack.pop();
            }
            if stack.last().unwrap().0 < width {
                let d = stack.last().unwrap().1 + 1;
                stack.push((width, d));
            }
            stack.last().unwrap().1 * 4
        };

        let (code, comment) = match comment_start(trimmed) {
            Some(idx) => (trimmed[..idx].trim_end(), Some(&trimmed[idx..])),
            None => (trimmed, None),
        };
        let mut line = " ".repeat(new_indent);
        let spaced = space_code(code);
        line.push_str(spaced.trim_end());
        if let Some(c) = comment {
            if !spaced.trim().is_empty() {
                line.push(' ');
            }
            line.push_str(c);
        }
        out.push_str(line.trim_end());
        out.push('\n');

        if bracket_depth == 0 {
            bracket_open = (width, new_indent / 4);
        }
        bracket_depth = (bracket_depth + bracket_delta(code)).max(0);
    }

    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::format_source;

    #[test]
    fn keeps_fat_arrow_and_double_equals() {
        let out = format_source("fn f(x: Int):\n    match x:\n        1 => 2\n    if x==1:\n        return 1\n");
        assert!(out.contains("1 => 2"), "{out}");
        assert!(out.contains("if x == 1:"), "{out}");
        assert!(!out.contains("= >") && !out.contains("= ="));
    }

    #[test]
    fn receive_arms_and_records() {
        let src = "fn f():\n    let who = receive:\n        (op: \"take\", from: p) => p\n        (op:\"stop\")=> -1\n    receive:\n    after 5 => 0\n";
        let out = format_source(src);
        assert!(out.contains("(op: \"take\", from: p) => p"), "{out}");
        assert!(out.contains("(op:\"stop\") => -1"), "{out}");
    }

    #[test]
    fn strings_and_comments_untouched() {
        let out = format_source("fn main():\n    println(\"a==b,c  =>d\")   # x=1,2\n");
        assert!(out.contains("println(\"a==b,c  =>d\") # x=1,2"), "{out}");
    }

    #[test]
    fn idempotent_and_tabs() {
        let src = "fn main():\n\tlet x=1\n\n\n\tif x>=1:\n\t\treturn x+1\n";
        let once = format_source(src);
        assert_eq!(once, "fn main():\n    let x = 1\n\n    if x >= 1:\n        return x + 1\n");
        assert_eq!(format_source(&once), once);
    }

    #[test]
    fn multiline_brackets_and_unary_minus() {
        let src = "fn main():\n    let a = [\n        1,\n        -2,\n    ]\n    let b = a[0]- 1\n    return -b\n";
        let out = format_source(src);
        assert!(out.contains("        -2,"), "{out}");
        assert!(out.contains("return -b"), "{out}");
    }

    fn mesh_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    mesh_files(&p, out);
                } else if p.extension().is_some_and(|x| x == "mesh") {
                    out.push(p);
                }
            }
        }
    }

    /// Formatting must not change the token stream the parser sees, and
    /// formatting twice must change nothing. `MESH_FMT_EXTRA_DIRS` (colon
    /// separated) adds more directories to the repo's own examples and stdlib.
    #[test]
    fn formatting_preserves_tokens_and_is_idempotent() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        mesh_files(&root.join("examples"), &mut files);
        mesh_files(&root.join("stdlib"), &mut files);
        if let Ok(extra) = std::env::var("MESH_FMT_EXTRA_DIRS") {
            for d in extra.split(':').filter(|d| !d.is_empty()) {
                mesh_files(std::path::Path::new(d), &mut files);
            }
        }
        assert!(!files.is_empty());
        for f in files {
            let src = std::fs::read_to_string(&f).unwrap();
            let once = format_source(&src);
            assert_eq!(
                crate::syntax::layout::layout(&src),
                crate::syntax::layout::layout(&once),
                "formatting changed the tokens of {}",
                f.display()
            );
            assert_eq!(format_source(&once), once, "not idempotent: {}", f.display());
        }
    }
}
