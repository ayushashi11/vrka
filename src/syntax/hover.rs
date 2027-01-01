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

fn describe(module: &Module, word: &str) -> Option<String> {
    for item in &module.items {
        let Item::Decl(decl) = item else { continue };
        match decl {
            Decl::Fn(f) if f.name == word => {
                return Some(sig(&f.name, &f.type_params, &f.params, &f.ret_type));
            }
            Decl::Struct(s) if s.name == word => {
                let fields = s.fields.iter().map(|f| format!("    {}: {}", f.name, ann(&f.type_ann))).collect::<Vec<_>>();
                return Some(format!("struct {}{}:\n{}", s.name, generics(&s.type_params), fields.join("\n")));
            }
            Decl::Enum(e) => {
                if e.name == word {
                    let vs = e.variants.iter().map(|v| format!("    {}", variant(v))).collect::<Vec<_>>();
                    return Some(format!("enum {}{}:\n{}", e.name, generics(&e.type_params), vs.join("\n")));
                }
                if let Some(v) = e.variants.iter().find(|v| v.name == word) {
                    return Some(format!("{}.{}", e.name, variant(v)));
                }
            }
            Decl::Protocol(p) => {
                if p.name == word {
                    return Some(format!("protocol {}{}", p.name, generics(&p.type_params)));
                }
                if let Some(m) = p.methods.iter().find(|m| m.name == word) {
                    return Some(format!("{}.{}", p.name, sig(&m.name, &m.type_params, &m.params, &m.ret_type)));
                }
            }
            Decl::Impl(i) => {
                if let Some(m) = i.methods.iter().find(|m| m.name == word) {
                    return Some(format!("{}.{}", ann(&i.target_type), sig(&m.name, &m.type_params, &m.params, &m.ret_type)));
                }
            }
            _ => {}
        }
    }
    None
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
}
