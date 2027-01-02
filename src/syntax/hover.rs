//! Hover support: describes the declaration named under a source position.
//!
//! Inferred types are not mapped back to source positions, so this reports
//! declaration signatures (functions, methods, structs, enums, variants,
//! protocols) and builtin docs, and returns `None` for anything else.

use crate::syntax::cst::*;

fn ann(t: &TypeAnn) -> String {
    match t {
        TypeAnn::Named { name, args, .. } if args.is_empty() => name.clone(),
        TypeAnn::Named { name, args, .. } => {
            format!("{}[{}]", name, args.iter().map(ann).collect::<Vec<_>>().join(", "))
        }
        TypeAnn::Tuple(items, _) => {
            format!("({})", items.iter().map(ann).collect::<Vec<_>>().join(", "))
        }
        TypeAnn::Fn { params, ret, .. } => {
            format!("fn({}) -> {}", params.iter().map(ann).collect::<Vec<_>>().join(", "), ann(ret))
        }
    }
}

fn generics(params: &[String]) -> String {
    if params.is_empty() { String::new() } else { format!("[{}]", params.join(", ")) }
}

fn sig(name: &str, type_params: &[String], params: &[Param], ret: &Option<TypeAnn>) -> String {
    let ps = params
        .iter()
        .map(|p| match &p.type_ann {
            Some(t) => format!("{}: {}", p.name, ann(t)),
            None => p.name.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let r = ret.as_ref().map(|t| format!(" -> {}", ann(t))).unwrap_or_default();
    format!("fn {}{}({}){}", name, generics(type_params), ps, r)
}

fn format_with_attrs(signature: String, attrs: &[Attr]) -> String {
    let mut lines = vec![signature];
    for attr in attrs {
        if attr.name == "doc" {
            for arg in &attr.args {
                if let AttrArg::String(text) = arg {
                    lines.push(text.clone());
                }
            }
        } else if attr.name == "deprecated" {
            let reason = attr.args.iter().find_map(|a| match a {
                AttrArg::String(text) => Some(text.as_str()),
                _ => None,
            });
            match reason {
                Some(r) if !r.is_empty() => lines.push(format!("Deprecated: {}", r)),
                _ => lines.push("Deprecated".to_string()),
            }
        }
    }
    lines.join("\n\n")
}

fn describe_binding(stmt: &Stmt, word: &str) -> Option<String> {
    match stmt {
        Stmt::Let { attrs, name, type_ann, .. } if name == word && !attrs.is_empty() => {
            let sig = match type_ann {
                Some(t) => format!("let {}: {}", name, ann(t)),
                None => format!("let {}", name),
            };
            Some(format_with_attrs(sig, attrs))
        }
        Stmt::Const { attrs, name, type_ann, is_static, frozen, .. } if name == word && !attrs.is_empty() => {
            let kw = match (*is_static, *frozen) {
                (true, true) => "static const",
                (true, false) => "static",
                _ => "const",
            };
            let sig = match type_ann {
                Some(t) => format!("{} {}: {}", kw, name, ann(t)),
                None => format!("{} {}", kw, name),
            };
            Some(format_with_attrs(sig, attrs))
        }
        _ => None,
    }
}

fn describe_stmt_bindings(module: &Module, word: &str) -> Option<String> {
    let found = std::cell::RefCell::new(None);
    let mut check = |s: &Stmt| {
        if found.borrow().is_none()
            && let Some(d) = describe_binding(s, word)
        {
            *found.borrow_mut() = Some(d);
        }
    };
    let mut noop_expr = |_e: &Expr| {};
    for item in &module.items {
        match item {
            Item::Stmt(s) => {
                check(s);
                let b = Block { stmts: vec![s.clone()], tail_expr: None, span: s.span() };
                crate::syntax::walk::block(&b, true, &mut noop_expr, &mut check);
            }
            Item::Decl(Decl::Fn(f)) => {
                crate::syntax::walk::block(&f.body, true, &mut noop_expr, &mut check);
            }
            Item::Decl(Decl::Impl(i)) => {
                for m in &i.methods {
                    crate::syntax::walk::block(&m.body, true, &mut noop_expr, &mut check);
                }
            }
            Item::Decl(_) => {}
        }
        if let Some(res) = found.borrow().clone() {
            return Some(res);
        }
    }
    None
}

fn describe(module: &Module, word: &str) -> Option<String> {
    for item in &module.items {
        let Item::Decl(decl) = item else { continue };
        match decl {
            Decl::Fn(f) if f.name == word => {
                let prefix = if f.is_macro { "macro " } else { "" };
                return Some(format_with_attrs(format!("{}{}", prefix, sig(&f.name, &f.type_params, &f.params, &f.ret_type)), &f.attrs));
            }
            Decl::Struct(s) if s.name == word => {
                let fields = s.fields.iter().map(|f| format!("    {}: {}", f.name, ann(&f.type_ann))).collect::<Vec<_>>();
                return Some(format_with_attrs(format!("struct {}{}:\n{}", s.name, generics(&s.type_params), fields.join("\n")), &s.attrs));
            }
            Decl::Struct(s) => {
                if let Some(f) = s.fields.iter().find(|f| f.name == word) {
                    return Some(format_with_attrs(format!("{}.{}: {}", s.name, f.name, ann(&f.type_ann)), &f.attrs));
                }
            }
            Decl::Enum(e) => {
                if e.name == word {
                    let vs = e.variants.iter().map(|v| format!("    {}", variant(v))).collect::<Vec<_>>();
                    return Some(format_with_attrs(format!("enum {}{}:\n{}", e.name, generics(&e.type_params), vs.join("\n")), &e.attrs));
                }
                if let Some(v) = e.variants.iter().find(|v| v.name == word) {
                    return Some(format_with_attrs(format!("{}.{}", e.name, variant(v)), &v.attrs));
                }
            }
            Decl::Protocol(p) => {
                if p.name == word {
                    return Some(format_with_attrs(format!("protocol {}{}", p.name, generics(&p.type_params)), &p.attrs));
                }
                if let Some(m) = p.methods.iter().find(|m| m.name == word) {
                    return Some(format!("{}.{}", p.name, sig(&m.name, &m.type_params, &m.params, &m.ret_type)));
                }
                if let Some(prop) = p.properties.iter().find(|prop| prop.name == word) {
                    return Some(format_with_attrs(format!("{}.{}: {}", p.name, prop.name, ann(&prop.type_ann)), &prop.attrs));
                }
            }
            Decl::Impl(i) => {
                if let Some(m) = i.methods.iter().find(|m| m.name == word) {
                    return Some(format_with_attrs(format!("{}.{}", ann(&i.target_type), sig(&m.name, &m.type_params, &m.params, &m.ret_type)), &m.attrs));
                }
            }
            _ => {}
        }
    }
    describe_stmt_bindings(module, word)
}

fn variant(v: &VariantDef) -> String {
    if v.payload.is_empty() {
        v.name.clone()
    } else {
        format!("{}({})", v.name, v.payload.iter().map(ann).collect::<Vec<_>>().join(", "))
    }
}

/// The identifier covering the 1-based `line`/`col` (col counted in chars).
fn word_at(src: &str, line: usize, col: usize) -> Option<String> {
    let text = src.lines().nth(line.checked_sub(1)?)?;
    let chars: Vec<char> = text.chars().collect();
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut i = col.checked_sub(1)?;
    if i >= chars.len() || !is_word(chars[i]) {
        return None;
    }
    while i > 0 && is_word(chars[i - 1]) {
        i -= 1;
    }
    let mut j = i;
    while j < chars.len() && is_word(chars[j]) {
        j += 1;
    }
    let w: String = chars[i..j].iter().collect();
    if w.chars().next()?.is_ascii_digit() { None } else { Some(w) }
}

/// Markdown-free plain text description of the symbol at `line`/`col`, or
/// `None` when nothing known is there.
pub fn hover_at(src: &str, line: usize, col: usize) -> Option<String> {
    let word = word_at(src, line, col)?;
    if let Ok(module) = crate::syntax::parse(src) {
        if let Some(d) = describe(&module, &word) {
            return Some(d);
        }
    }
    crate::builtins::Builtins::get(&word).map(|b| format!("builtin {}: {}", b.name, b.doc))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "struct P:\n    x: Int\n\nfn add(a: Int, b: Int) -> Int:\n    return a + b\n\nfn main():\n    let p = add(1, 2)\n    println(p)\n";

    #[test]
    fn describes_functions_and_structs() {
        assert_eq!(hover_at(SRC, 8, 14).as_deref(), Some("fn add(a: Int, b: Int) -> Int"));
        assert_eq!(hover_at(SRC, 1, 8).as_deref(), Some("struct P:\n    x: Int"));
    }

    #[test]
    fn builtin_and_unknown() {
        assert!(hover_at(SRC, 9, 6).unwrap().starts_with("builtin println"));
        assert_eq!(hover_at(SRC, 8, 9), None); // local `p`
        assert_eq!(hover_at(SRC, 3, 1), None); // blank line
    }

    #[test]
    fn shows_doc_and_deprecated_attrs() {
        let src = "@doc(\"Adds two numbers\")\n@deprecated(\"use sum()\")\n@custom(42, ok)\nfn add(a: Int, b: Int) -> Int:\n    return a + b\n";
        let got = hover_at(src, 4, 5).unwrap();
        assert!(got.contains("fn add(a: Int, b: Int) -> Int"));
        assert!(got.contains("Adds two numbers"));
        assert!(got.contains("Deprecated: use sum()"));
    }

    #[test]
    fn shows_doc_on_let_binding() {
        let src = "fn main():\n    @doc(\"Current document buffer\")\n    let doc: String = \"\"\n    println(doc)\n";
        let got = hover_at(src, 4, 13).unwrap();
        assert!(got.contains("let doc: String"));
        assert!(got.contains("Current document buffer"));
    }

    #[test]
    fn shows_doc_on_struct_field() {
        let src = "struct Point: {\n    @doc(\"The x value\")\n    x: Int,\n    @doc(\"The y value\")\n    y: Int,\n}\n";
        let got = hover_at(src, 3, 5).unwrap();
        assert!(got.contains("Point.x: Int"));
        assert!(got.contains("The x value"));
    }
}
