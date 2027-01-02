//! First-class Syntax & Tooling Library for Mesh
//! Exposes lexer, layout preprocessor, parser, type checker, and formatter
//! directly to Mesh scripts via FFI.

use crate::syntax::lexer::Lexer;
use crate::syntax::token::TokenKind;
use crate::syntax::{layout, parse};
use crate::{TypeInferrer, build_ssa_program};
use std::collections::HashMap;
use vm_ffi::{FfiError, FfiFunction, FfiRegistry, FfiResult, FfiType, FfiValue, RawFfiFunction};

macro_rules! syntax_ffi_function {
    ($name:ident, $arity:expr, $ret_type:expr, $description:expr, |$args:ident| $body:expr) => {
        pub struct $name;

        impl RawFfiFunction for $name {
            fn call(&self, _ctx: &mut dyn vm_ffi::FfiContext, args: Vec<FfiValue>) -> FfiResult {
                if args.len() != $arity {
                    return Err(FfiError::ArgumentCount {
                        expected: $arity,
                        got: args.len(),
                    });
                }
                let handler = |$args: Vec<FfiValue>| -> Result<FfiValue, FfiError> { $body };
                handler(args).map(Into::into)
            }

            fn name(&self) -> &str {
                stringify!($name)
            }

            fn arity(&self) -> usize {
                $arity
            }

            fn return_type(&self) -> FfiType {
                $ret_type
            }

            fn description(&self) -> Option<&str> {
                Some($description)
            }
        }

        impl FfiFunction for $name {}
    };
}

fn extract_string(val: &FfiValue) -> Result<String, FfiError> {
    match val {
        FfiValue::String(s) => Ok(s.clone()),
        FfiValue::Atom(s) => Ok(s.clone()),
        other => Err(FfiError::ArgumentType {
            expected: "String".to_string(),
            got: other.type_name().to_string(),
        }),
    }
}

// ── 1. mesh_lex(source: String) -> Array<TokenObject> ────────────────────────
syntax_ffi_function!(
    MeshLex,
    1,
    FfiType::Array,
    "Lexes Mesh source into an array of token objects",
    |args| {
        let src = extract_string(&args[0])?;
        let mut lexer = Lexer::new(&src);
        let mut tokens = Vec::new();

        loop {
            let tok = lexer.next_token();
            let is_eof = tok.kind == TokenKind::Eof;

            let mut map = HashMap::new();
            map.insert(
                "kind".to_string(),
                FfiValue::String(format!("{:?}", tok.kind)),
            );
            map.insert("line".to_string(), FfiValue::Integer(tok.span.line as i64));
            map.insert("col".to_string(), FfiValue::Integer(tok.span.col as i64));
            map.insert(
                "start".to_string(),
                FfiValue::Integer(tok.span.start as i64),
            );
            map.insert("end".to_string(), FfiValue::Integer(tok.span.end as i64));

            let text = if tok.span.end <= src.len() && tok.span.start <= tok.span.end {
                src[tok.span.start..tok.span.end].to_string()
            } else {
                String::new()
            };
            map.insert("text".to_string(), FfiValue::String(text));

            tokens.push(FfiValue::Object(map));
            if is_eof {
                break;
            }
        }

        Ok(FfiValue::Array(tokens))
    }
);

// ── 2. mesh_layout(source: String) -> String ─────────────────────────────────
syntax_ffi_function!(
    MeshLayout,
    1,
    FfiType::String,
    "Preprocesses indentation layout into explicit block braces",
    |args| {
        let src = extract_string(&args[0])?;
        let laid_out = layout::layout(&src);
        Ok(FfiValue::String(laid_out))
    }
);

// ── 3. mesh_check(source: String) / mesh_check_at(source, path) ──────────────

fn diagnostic_with_severity(message: String, line: usize, col: usize, severity: i64) -> FfiValue {
    let mut map = HashMap::new();
    map.insert("message".to_string(), FfiValue::String(message));
    map.insert("line".to_string(), FfiValue::Integer(line as i64));
    map.insert("col".to_string(), FfiValue::Integer(col as i64));
    map.insert("severity".to_string(), FfiValue::Integer(severity));
    FfiValue::Object(map)
}

fn diagnostic(message: String, line: usize, col: usize) -> FfiValue {
    diagnostic_with_severity(message, line, col, 1) // Error
}

fn warning(message: String, line: usize, col: usize) -> FfiValue {
    diagnostic_with_severity(message, line, col, 2) // Warning
}

fn deprecated_reason(attrs: &[crate::syntax::cst::Attr]) -> Option<String> {
    let attr = attrs.iter().find(|a| a.name == "deprecated")?;
    let reason = attr.args.iter().find_map(|a| match a {
        crate::syntax::cst::AttrArg::String(s) => Some(s.clone()),
        _ => None,
    });
    Some(reason.unwrap_or_default())
}

fn deprecated_warnings(module: &crate::syntax::cst::Module) -> Vec<FfiValue> {
    use crate::syntax::cst::{Decl, Expr, Item, Stmt};
    let mut deprecated: HashMap<String, String> = HashMap::new();
    let mut deprecated_fields: HashMap<String, String> = HashMap::new();
    for item in &module.items {
        match item {
            Item::Decl(Decl::Fn(f)) => {
                if let Some(reason) = deprecated_reason(&f.attrs) {
                    deprecated.insert(f.name.clone(), reason);
                }
            }
            Item::Decl(Decl::Struct(s)) => {
                if let Some(reason) = deprecated_reason(&s.attrs) {
                    deprecated.insert(s.name.clone(), reason);
                }
                for f in &s.fields {
                    if let Some(reason) = deprecated_reason(&f.attrs) {
                        deprecated_fields.insert(f.name.clone(), reason);
                    }
                }
            }
            Item::Decl(Decl::Enum(e)) => {
                if let Some(reason) = deprecated_reason(&e.attrs) {
                    deprecated.insert(e.name.clone(), reason);
                }
                for v in &e.variants {
                    if let Some(reason) = deprecated_reason(&v.attrs) {
                        deprecated.insert(v.name.clone(), reason);
                    }
                }
            }
            Item::Decl(Decl::Protocol(p)) => {
                if let Some(reason) = deprecated_reason(&p.attrs) {
                    deprecated.insert(p.name.clone(), reason);
                }
                for prop in &p.properties {
                    if let Some(reason) = deprecated_reason(&prop.attrs) {
                        deprecated_fields.insert(prop.name.clone(), reason);
                    }
                }
            }
            Item::Decl(Decl::Impl(i)) => {
                for m in &i.methods {
                    if let Some(reason) = deprecated_reason(&m.attrs) {
                        deprecated.insert(m.name.clone(), reason);
                    }
                }
            }
            Item::Decl(Decl::Import(_)) | Item::Stmt(_) => {}
        }
    }
    let mut record_stmt = |s: &Stmt| match s {
        Stmt::Let { attrs, name, .. } | Stmt::Const { attrs, name, .. } => {
            if let Some(reason) = deprecated_reason(attrs) {
                deprecated.insert(name.clone(), reason);
            }
        }
        _ => {}
    };
    let mut noop_expr = |_e: &Expr| {};
    for item in &module.items {
        match item {
            Item::Stmt(s) => {
                record_stmt(s);
                let b = crate::syntax::cst::Block {
                    stmts: vec![s.clone()],
                    tail_expr: None,
                    span: s.span(),
                };
                crate::syntax::walk::block(&b, true, &mut noop_expr, &mut record_stmt);
            }
            Item::Decl(Decl::Fn(f)) => {
                crate::syntax::walk::block(&f.body, true, &mut noop_expr, &mut record_stmt);
            }
            Item::Decl(Decl::Impl(i)) => {
                for m in &i.methods {
                    crate::syntax::walk::block(&m.body, true, &mut noop_expr, &mut record_stmt);
                }
            }
            Item::Decl(_) => {}
        }
    }
    if deprecated.is_empty() && deprecated_fields.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut check_expr = |e: &Expr| match e {
        Expr::Ident(name, span) => {
            if let Some(reason) = deprecated.get(name) {
                let msg = if reason.is_empty() {
                    format!("'{}' is deprecated", name)
                } else {
                    format!("'{}' is deprecated: {}", name, reason)
                };
                out.push(warning(msg, span.line, span.col));
            }
        }
        Expr::FieldAccess { field, span, .. } => {
            if let Some(reason) = deprecated_fields.get(field) {
                let msg = if reason.is_empty() {
                    format!("field '{}' is deprecated", field)
                } else {
                    format!("field '{}' is deprecated: {}", field, reason)
                };
                out.push(warning(msg, span.line, span.col));
            }
        }
        _ => {}
    };
    let mut noop_stmt = |_s: &crate::syntax::cst::Stmt| {};
    for item in &module.items {
        match item {
            Item::Decl(Decl::Fn(f)) => {
                crate::syntax::walk::block(&f.body, true, &mut check_expr, &mut noop_stmt);
            }
            Item::Decl(Decl::Impl(i)) => {
                for m in &i.methods {
                    crate::syntax::walk::block(&m.body, true, &mut check_expr, &mut noop_stmt);
                }
            }
            Item::Stmt(s) => {
                let b = crate::syntax::cst::Block {
                    stmts: vec![s.clone()],
                    tail_expr: None,
                    span: s.span(),
                };
                crate::syntax::walk::block(&b, true, &mut check_expr, &mut noop_stmt);
            }
            _ => {}
        }
    }
    out
}

/// Runs the same front end as `compile_with_path` (parse, prelude, imports,
/// name resolution, type inference) and returns the first error found, or any
/// `@deprecated` warnings when checking succeeds.
/// Lines and columns are 1-based positions in `src`. A type error is placed at
/// the instruction whose constraint failed (1:1 if none was recorded).
pub fn check_source(src: &str, path: Option<&str>) -> Vec<FfiValue> {
    let file = path.map(std::path::PathBuf::from);
    let file_label = file
        .as_deref()
        .and_then(|p| p.to_str())
        .unwrap_or("<memory>");
    let mut module = match crate::syntax::parse_with_path(
        src,
        file.clone().unwrap_or_else(|| std::path::PathBuf::from("<memory>")),
    ) {
        Ok(m) => m,
        Err(e) => return vec![diagnostic(e.message, e.span.line, e.span.col)],
    };
    let macro_diags = crate::syntax::macros::expand_module(&mut module, file_label);
    let mut out_diags: Vec<FfiValue> = macro_diags
        .iter()
        .map(|d| diagnostic_with_severity(d.message.clone(), d.span.line, d.span.col, d.severity))
        .collect();
    if macro_diags.iter().any(|d| d.severity == 1) {
        return out_diags;
    }
    let loader = crate::ModuleLoader::new(
        file.as_deref().and_then(|p| p.parent().map(|d| d.to_path_buf())),
    );
    let resolved = match crate::sema::analyze(&module, loader) {
        Ok(r) => r,
        Err(e) => {
            let err = crate::CompileError::from(e);
            let (line, col) = err.location().unwrap_or((1, 1));
            out_diags.push(diagnostic(err.to_string(), line, col));
            return out_diags;
        }
    };
    let ssa = build_ssa_program(&resolved, &resolved.module);
    let mut inferrer = TypeInferrer::new();
    inferrer.register_program_declarations(&resolved, &resolved.module);
    match inferrer.infer_program(&ssa) {
        Ok(_) => {
            out_diags.extend(deprecated_warnings(&module));
            out_diags
        }
        Err(e) => {
            let err = crate::CompileError::from_type_error(e, inferrer.error_span);
            let (line, col) = err.location().unwrap_or((1, 1));
            out_diags.push(diagnostic(err.to_string(), line, col));
            out_diags
        }
    }
}

syntax_ffi_function!(
    MeshCheck,
    1,
    FfiType::Array,
    "Checks Mesh source for parse, semantic, or type errors",
    |args| {
        let src = extract_string(&args[0])?;
        Ok(FfiValue::Array(check_source(&src, None)))
    }
);

syntax_ffi_function!(
    MeshCheckAt,
    2,
    FfiType::Array,
    "Like mesh_check, but resolves imports relative to the given file path",
    |args| {
        let src = extract_string(&args[0])?;
        let path = extract_string(&args[1])?;
        Ok(FfiValue::Array(check_source(&src, Some(&path))))
    }
);

syntax_ffi_function!(
    MeshHover,
    3,
    FfiType::String,
    "Describes the declaration at a 1-based line and column; empty string when unknown",
    |args| {
        let src = extract_string(&args[0])?;
        let int = |v: &FfiValue| match v {
            FfiValue::Integer(i) if *i >= 0 => Ok(*i as usize),
            other => Err(FfiError::ArgumentType {
                expected: "Integer".to_string(),
                got: other.type_name().to_string(),
            }),
        };
        let (line, col) = (int(&args[1])?, int(&args[2])?);
        Ok(FfiValue::String(crate::syntax::hover::hover_at(&src, line, col).unwrap_or_default()))
    }
);

syntax_ffi_function!(
    MeshByteLen,
    1,
    FfiType::Int,
    "Length of a string in UTF-8 bytes",
    |args| {
        let src = extract_string(&args[0])?;
        Ok(FfiValue::Integer(src.len() as i64))
    }
);

// ── 4. mesh_format(source: String) -> String ─────────────────────────────────
syntax_ffi_function!(
    MeshFormat,
    1,
    FfiType::String,
    "Formats Mesh source code with standard 4-space indentation and spacing",
    |args| {
        let src = extract_string(&args[0])?;
        Ok(FfiValue::String(crate::syntax::format::format_source(&src)))
    }
);

// ── 5. mesh_parse_ast(source: String) -> String ──────────────────────────────
syntax_ffi_function!(
    MeshParseAst,
    1,
    FfiType::String,
    "Parses source code and returns the CST debug representation",
    |args| {
        let src = extract_string(&args[0])?;
        match parse(&src) {
            Ok(module) => Ok(FfiValue::String(format!("{:#?}", module))),
            Err(e) => Err(FfiError::RuntimeError(format!(
                "Parse error at {}:{}: {}",
                e.span.line, e.span.col, e.message
            ))),
        }
    }
);

/// Register all syntax tools in the FFI registry
pub fn register_syntax_library(registry: &mut FfiRegistry) {
    registry.register(MeshLex);
    registry.register(MeshLayout);
    registry.register(MeshCheck);
    registry.register(MeshCheckAt);
    registry.register(MeshHover);
    registry.register(MeshByteLen);
    registry.register(MeshFormat);
    registry.register(MeshParseAst);
}

/// Direct FFI registration callback
pub unsafe extern "Rust" fn register_syntax_library_ffi(registry: &mut FfiRegistry) {
    register_syntax_library(registry);
}

/// Helper to ensure all VM worker threads have the syntax library loaded
pub fn ensure_syntax_library_registered() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        vmm::builtin::native_lib::register_rust_plugin(register_syntax_library_ffi);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first(diags: &[FfiValue]) -> (String, i64, i64) {
        match &diags[0] {
            FfiValue::Object(m) => {
                let int = |k: &str| match m.get(k) {
                    Some(FfiValue::Integer(n)) => *n,
                    _ => panic!("missing {k}"),
                };
                let msg = match m.get("message") {
                    Some(FfiValue::String(s)) => s.clone(),
                    _ => panic!("missing message"),
                };
                (msg, int("line"), int("col"))
            }
            other => panic!("not an object: {other:?}"),
        }
    }

    #[test]
    fn check_points_at_the_real_line_and_column() {
        let d = check_source("fn main():\n\n    # note\n    let a = 1\n    let b = zzz\n", None);
        let (msg, line, col) = first(&d);
        assert!(msg.contains("zzz"), "{msg}");
        assert_eq!((line, col), (5, 13));
    }

    #[test]
    fn type_mismatch_reports_its_line() {
        let src = "fn add(a: Int, b: Int) -> Int:\n    return a + b\n\nfn main():\n    let y = 1\n\n    let z = add(y, \"no\")\n    println(z)\n";
        let (msg, line, col) = first(&check_source(src, None));
        assert!(msg.contains("Type mismatch"), "{msg}");
        assert_eq!((line, col), (7, 13));
        // moving the offending call moves the reported line
        let moved = format!("\n\n{src}");
        assert_eq!(first(&check_source(&moved, None)).1, 9);
    }

    #[test]
    fn check_accepts_the_prelude_result_type() {
        let src = "fn half(s: String) -> Result[Int, String]:\n    return match s.to_int():\n        :ok(n) => :ok(n / 2)\n        :err(e) => :err(e)\nfn main():\n    return match half(\"10\"):\n        :ok(n) => n\n        :err(_) => -1\n";
        assert!(check_source(src, None).is_empty());
    }

    #[test]
    fn check_accepts_receive_with_arms() {
        let src = "fn main():\n    let me = 0\n    receive:\n        (op: \"go\", n: k) => me = k\n";
        let d = check_source(src, None);
        assert!(d.is_empty(), "{d:?}");
    }

    #[test]
    fn parse_errors_have_real_positions() {
        let d = check_source("fn main():\n    let = 1\n", None);
        let (_, line, _) = first(&d);
        assert_eq!(line, 2);
    }
}
