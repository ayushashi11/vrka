//! Built-in freestanding macro expansion pass (`name!(...)`).
//!
//! Runs right after parsing and before semantic analysis / type inference,
//! expanding macro calls into normal CST expressions and collecting compile-time
//! diagnostics (warnings and errors) that also surface in the LSP.

use std::collections::HashMap;
use std::path::PathBuf;

use super::cst::*;
use super::parser::ParseError;
use super::token::Span;

const MAX_MACRO_DEPTH: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacroDiagnostic {
    pub message: String,
    pub span: Span,
    /// LSP severity: 1 = error, 2 = warning
    pub severity: i64,
}

/// Expands all freestanding macro calls in `module` in place.
/// User-defined `macro fn` definitions are extracted, executed inside IonVM
/// when invoked, and stripped from `module` so they incur zero runtime cost.
/// Returns collected warnings/errors without aborting on the first diagnostic.
pub fn expand_module(module: &mut Module, file_label: &str) -> Vec<MacroDiagnostic> {
    let mut diags = Vec::new();
    let mut user_macros: Vec<FnDef> = Vec::new();
    let mut remaining_items = Vec::with_capacity(module.items.len());
    for item in module.items.drain(..) {
        match item {
            Item::Decl(Decl::Fn(mut f)) if f.is_macro => {
                f.is_macro = false;
                user_macros.push(f);
            }
            other => remaining_items.push(other),
        }
    }
    module.items = remaining_items;
    let user_map: HashMap<String, usize> = user_macros
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.clone(), i))
        .collect();
    let ctx = ExpandCtx {
        file_label,
        user_macros: &user_macros,
        user_map: &user_map,
    };

    for item in &mut module.items {
        match item {
            Item::Decl(Decl::Fn(f)) => expand_block(&mut f.body, &ctx, 0, &mut diags),
            Item::Decl(Decl::Impl(i)) => {
                for m in &mut i.methods {
                    expand_block(&mut m.body, &ctx, 0, &mut diags);
                }
            }
            Item::Stmt(s) => expand_stmt(s, &ctx, 0, &mut diags),
            Item::Decl(_) => {}
        }
    }
    diags
}

struct ExpandCtx<'a> {
    file_label: &'a str,
    user_macros: &'a [FnDef],
    user_map: &'a HashMap<String, usize>,
}

fn run_user_macro(
    ctx: &ExpandCtx<'_>,
    name: &str,
    args: &[Expr],
    span: Span,
) -> Result<String, String> {
    let Some(&idx) = ctx.user_map.get(name) else {
        return Err(format!("Unknown macro '{}!'", name));
    };
    let target = &ctx.user_macros[idx];
    if args.len() != target.params.len() {
        return Err(format!(
            "macro '{}!' expected {} argument(s), got {}",
            name,
            target.params.len(),
            args.len()
        ));
    }

    let mut items: Vec<Item> = ctx
        .user_macros
        .iter()
        .cloned()
        .map(|f| Item::Decl(Decl::Fn(f)))
        .collect();

    let call_args: Vec<Expr> = args
        .iter()
        .map(|a| Expr::Literal(LitVal::String(fmt_expr(a)), span))
        .collect();
    let call_expr = Expr::Call {
        callee: Box::new(Expr::Ident(name.to_string(), span)),
        args: call_args,
        span,
    };
    let main_fn = FnDef {
        attrs: vec![],
        is_macro: false,
        name: "main".to_string(),
        type_params: vec![],
        params: vec![],
        ret_type: None,
        body: Block {
            stmts: vec![Stmt::Return {
                val: Some(call_expr),
                span,
            }],
            tail_expr: None,
            span,
        },
        span,
    };
    items.push(Item::Decl(Decl::Fn(main_fn)));

    let macro_mod = Module {
        items,
        path: PathBuf::from(format!("<macro:{}>", name)),
        span,
    };
    let loader = crate::ModuleLoader::new(None);
    let resolved = crate::sema::analyze(&macro_mod, loader)
        .map_err(|e| format!("macro '{}!' compile error: {}", name, crate::CompileError::from(e)))?;
    let ssa = crate::mir::builder::build_ssa_program(&resolved, &resolved.module);
    let mut inferrer = crate::types::infer::TypeInferrer::new();
    inferrer.register_program_declarations(&resolved, &resolved.module);
    let type_maps = inferrer
        .infer_program(&ssa)
        .map_err(|e| format!("macro '{}!' type error: {}", name, e))?;
    let bytecode = crate::CodeEmitter::emit_program_with_types(&ssa, Some(&type_maps));

    crate::syntax::service::ensure_syntax_library_registered();
    let mut vm = vmm::vm::IonVM::new(bytecode)
        .map_err(|e| format!("macro '{}!' VM init error: {}", name, e))?;
    vm.run()
        .map_err(|e| format!("macro '{}!' runtime error: {}", name, e))?;

    match vm.entrypoint_return() {
        Some(vmm::lang::types::Value::String(s)) => Ok(s),
        Some(other) => Err(format!(
            "macro '{}!' must return a String, got {:?}",
            name, other
        )),
        None => Err(format!("macro '{}!' did not return a value", name)),
    }
}

/// Formats a macro diagnostic as a `ParseError` if it is a hard error.
pub fn first_error(diags: &[MacroDiagnostic]) -> Option<ParseError> {
    diags
        .iter()
        .find(|d| d.severity == 1)
        .map(|d| ParseError::new(d.message.clone(), d.span))
}

fn expand_block(block: &mut Block, ctx: &ExpandCtx<'_>, depth: usize, diags: &mut Vec<MacroDiagnostic>) {
    for stmt in &mut block.stmts {
        expand_stmt(stmt, ctx, depth, diags);
    }
    if let Some(tail) = &mut block.tail_expr {
        expand_expr(tail, ctx, depth, diags);
    }
}

fn expand_stmt(stmt: &mut Stmt, ctx: &ExpandCtx<'_>, depth: usize, diags: &mut Vec<MacroDiagnostic>) {
    match stmt {
        Stmt::Let { init, .. } | Stmt::Const { init, .. } => {
            expand_expr(init, ctx, depth, diags);
        }
        Stmt::Assign { target, val, .. } | Stmt::AugAssign { target, val, .. } => {
            expand_expr(target, ctx, depth, diags);
            expand_expr(val, ctx, depth, diags);
        }
        Stmt::While { cond, body, .. } => {
            expand_expr(cond, ctx, depth, diags);
            expand_block(body, ctx, depth, diags);
        }
        Stmt::Loop { body, .. } => expand_block(body, ctx, depth, diags),
        Stmt::Return { val, .. } => {
            if let Some(v) = val {
                expand_expr(v, ctx, depth, diags);
            }
        }
        Stmt::Break(_) | Stmt::Continue(_) => {}
        Stmt::Expr(e) => expand_expr(e, ctx, depth, diags),
    }
}

fn expand_expr(expr: &mut Expr, ctx: &ExpandCtx<'_>, depth: usize, diags: &mut Vec<MacroDiagnostic>) {
    // Expand nested macro calls in children first
    match expr {
        Expr::Literal(..) | Expr::Ident(..) | Expr::Atom(..) | Expr::Receive(_) => return,
        Expr::InterpolatedString(parts, _) => {
            for part in parts {
                if let StringPart::Expr(e) = part {
                    expand_expr(e, ctx, depth, diags);
                }
            }
            return;
        }
        Expr::Binary { left, right, .. } => {
            expand_expr(left, ctx, depth, diags);
            expand_expr(right, ctx, depth, diags);
            return;
        }
        Expr::Unary { operand, .. } => {
            expand_expr(operand, ctx, depth, diags);
            return;
        }
        Expr::Call { callee, args, .. } | Expr::Spawn { callee, args, .. } => {
            expand_expr(callee, ctx, depth, diags);
            for a in args {
                expand_expr(a, ctx, depth, diags);
            }
            return;
        }
        Expr::FieldAccess { base, .. } => {
            expand_expr(base, ctx, depth, diags);
            return;
        }
        Expr::Index { base, index, .. } => {
            expand_expr(base, ctx, depth, diags);
            expand_expr(index, ctx, depth, diags);
            return;
        }
        Expr::ArrayLit(items, _) | Expr::TupleLit(items, _) => {
            for x in items {
                expand_expr(x, ctx, depth, diags);
            }
            return;
        }
        Expr::RecordLit(fields, _) => {
            for (_, x) in fields {
                expand_expr(x, ctx, depth, diags);
            }
            return;
        }
        Expr::Block(b) => {
            expand_block(b, ctx, depth, diags);
            return;
        }
        Expr::If {
            cond,
            then_branch,
            else_branch,
            ..
        } => {
            expand_expr(cond, ctx, depth, diags);
            expand_block(then_branch, ctx, depth, diags);
            if let Some(b) = else_branch {
                expand_block(b, ctx, depth, diags);
            }
            return;
        }
        Expr::Match {
            target, arms, after, ..
        } => {
            expand_expr(target, ctx, depth, diags);
            for arm in arms {
                expand_expr(&mut arm.body, ctx, depth, diags);
            }
            if let Some(a) = after {
                expand_expr(&mut a.0, ctx, depth, diags);
                expand_expr(&mut a.1, ctx, depth, diags);
            }
            return;
        }
        Expr::Send {
            receiver, message, ..
        } => {
            expand_expr(receiver, ctx, depth, diags);
            expand_expr(message, ctx, depth, diags);
            return;
        }
        Expr::Lambda { body, .. } => {
            expand_block(body, ctx, depth, diags);
            return;
        }
        Expr::MacroCall { .. } => {}
    }

    let Expr::MacroCall { name, args, span } = expr else {
        return;
    };
    let name = name.clone();
    let span = *span;
    let mut args = std::mem::take(args);
    for a in &mut args {
        expand_expr(a, ctx, depth, diags);
    }

    match name.as_str() {
        "file" => {
            if !args.is_empty() {
                diags.push(MacroDiagnostic {
                    message: "file!() takes no arguments".to_string(),
                    span,
                    severity: 1,
                });
            }
            *expr = Expr::Literal(LitVal::String(ctx.file_label.to_string()), span);
        }
        "line" => {
            if !args.is_empty() {
                diags.push(MacroDiagnostic {
                    message: "line!() takes no arguments".to_string(),
                    span,
                    severity: 1,
                });
            }
            *expr = Expr::Literal(LitVal::Int(span.line as i64), span);
        }
        "col" => {
            if !args.is_empty() {
                diags.push(MacroDiagnostic {
                    message: "col!() takes no arguments".to_string(),
                    span,
                    severity: 1,
                });
            }
            *expr = Expr::Literal(LitVal::Int(span.col as i64), span);
        }
        "stringify" => {
            if args.len() != 1 {
                diags.push(MacroDiagnostic {
                    message: "stringify!(expr) expects exactly 1 argument".to_string(),
                    span,
                    severity: 1,
                });
                *expr = Expr::Literal(LitVal::String(String::new()), span);
            } else {
                *expr = Expr::Literal(LitVal::String(fmt_expr(&args[0])), span);
            }
        }
        "ident" => {
            if let [Expr::Ident(id, _)] = args.as_slice() {
                *expr = Expr::Ident(id.clone(), span);
            } else if let [Expr::Literal(LitVal::String(id), _)] = args.as_slice() {
                *expr = Expr::Ident(id.clone(), span);
            } else {
                diags.push(MacroDiagnostic {
                    message: "ident!(name) expects a single identifier or string literal".to_string(),
                    span,
                    severity: 1,
                });
                *expr = Expr::Literal(LitVal::Unit, span);
            }
        }
        "warn" => {
            let msg = match args.as_slice() {
                [Expr::Literal(LitVal::String(s), _)] => s.clone(),
                _ => {
                    diags.push(MacroDiagnostic {
                        message: "warn!(\"message\") expects a single string literal".to_string(),
                        span,
                        severity: 1,
                    });
                    *expr = Expr::Literal(LitVal::Unit, span);
                    return;
                }
            };
            diags.push(MacroDiagnostic {
                message: msg,
                span,
                severity: 2,
            });
            *expr = Expr::Literal(LitVal::Unit, span);
        }
        "error" => {
            let msg = match args.as_slice() {
                [Expr::Literal(LitVal::String(s), _)] => s.clone(),
                _ => "error!(\"message\") expects a single string literal".to_string(),
            };
            diags.push(MacroDiagnostic {
                message: msg,
                span,
                severity: 1,
            });
            *expr = Expr::Literal(LitVal::Unit, span);
        }
        other => {
            if depth >= MAX_MACRO_DEPTH {
                diags.push(MacroDiagnostic {
                    message: format!("Macro recursion limit ({}) exceeded expanding '{}!'", MAX_MACRO_DEPTH, other),
                    span,
                    severity: 1,
                });
                *expr = Expr::Literal(LitVal::Unit, span);
                return;
            }
            match run_user_macro(ctx, other, &args, span) {
                Ok(text) if text.starts_with("@warn:") => {
                    diags.push(MacroDiagnostic {
                        message: text.trim_start_matches("@warn:").trim().to_string(),
                        span,
                        severity: 2,
                    });
                    *expr = Expr::Literal(LitVal::Unit, span);
                }
                Ok(text) if text.starts_with("@error:") => {
                    diags.push(MacroDiagnostic {
                        message: text.trim_start_matches("@error:").trim().to_string(),
                        span,
                        severity: 1,
                    });
                    *expr = Expr::Literal(LitVal::Unit, span);
                }
                Ok(text) => match crate::syntax::parse_expression(&text) {
                    Ok(mut expanded) => {
                        expand_expr(&mut expanded, ctx, depth + 1, diags);
                        *expr = expanded;
                    }
                    Err(e) => {
                        diags.push(MacroDiagnostic {
                            message: format!("macro '{}!' produced invalid expression '{}': {}", other, text, e.message),
                            span,
                            severity: 1,
                        });
                        *expr = Expr::Literal(LitVal::Unit, span);
                    }
                },
                Err(msg) => {
                    diags.push(MacroDiagnostic {
                        message: msg,
                        span,
                        severity: 1,
                    });
                    *expr = Expr::Literal(LitVal::Unit, span);
                }
            }
        }
    }
}

fn fmt_expr(e: &Expr) -> String {
    match e {
        Expr::Literal(LitVal::Int(n), _) => n.to_string(),
        Expr::Literal(LitVal::Float(f), _) => f.to_string(),
        Expr::Literal(LitVal::String(s), _) => format!("\"{}\"", s),
        Expr::Literal(LitVal::Bool(b), _) => b.to_string(),
        Expr::Literal(LitVal::Unit, _) => "()".to_string(),
        Expr::Literal(LitVal::Nil, _) => "nil".to_string(),
        Expr::Ident(n, _) => n.clone(),
        Expr::Atom(a, _) => format!(":{}", a),
        Expr::Binary { left, op, right, .. } => {
            let sym = match op {
                BinOp::Add => "+",
                BinOp::Sub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
                BinOp::Rem => "%",
                BinOp::Eq => "==",
                BinOp::NotEq => "!=",
                BinOp::Lt => "<",
                BinOp::LtEq => "<=",
                BinOp::Gt => ">",
                BinOp::GtEq => ">=",
                BinOp::And => "and",
                BinOp::Or => "or",
            };
            format!("{} {} {}", fmt_expr(left), sym, fmt_expr(right))
        }
        Expr::Unary { op, operand, .. } => match op {
            UnaryOp::Neg => format!("-{}", fmt_expr(operand)),
            UnaryOp::Not => format!("not {}", fmt_expr(operand)),
        },
        Expr::Call { callee, args, .. } => {
            let a = args.iter().map(fmt_expr).collect::<Vec<_>>().join(", ");
            format!("{}({})", fmt_expr(callee), a)
        }
        Expr::MacroCall { name, args, .. } => {
            let a = args.iter().map(fmt_expr).collect::<Vec<_>>().join(", ");
            format!("{}!({})", name, a)
        }
        Expr::FieldAccess { base, field, .. } => format!("{}.{}", fmt_expr(base), field),
        Expr::Index { base, index, .. } => format!("{}[{}]", fmt_expr(base), fmt_expr(index)),
        Expr::ArrayLit(items, _) => {
            format!("[{}]", items.iter().map(fmt_expr).collect::<Vec<_>>().join(", "))
        }
        Expr::TupleLit(items, _) => {
            format!("({})", items.iter().map(fmt_expr).collect::<Vec<_>>().join(", "))
        }
        Expr::RecordLit(fields, _) => {
            let fs = fields
                .iter()
                .map(|(k, v)| format!("{}: {}", k, fmt_expr(v)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("({})", fs)
        }
        Expr::InterpolatedString(parts, _) => {
            let mut s = String::from("\"");
            for p in parts {
                match p {
                    StringPart::Literal(lit) => s.push_str(lit),
                    StringPart::Expr(ex) => {
                        s.push_str("${");
                        s.push_str(&fmt_expr(ex));
                        s.push('}');
                    }
                }
            }
            s.push('"');
            s
        }
        Expr::Spawn { callee, args, .. } => {
            let a = args.iter().map(fmt_expr).collect::<Vec<_>>().join(", ");
            format!("spawn {}({})", fmt_expr(callee), a)
        }
        Expr::Send { receiver, message, .. } => {
            format!("send({}, {})", fmt_expr(receiver), fmt_expr(message))
        }
        Expr::Receive(_) => "receive()".to_string(),
        Expr::Block(_) => "{ ... }".to_string(),
        Expr::If { .. } => "if ...".to_string(),
        Expr::Match { .. } => "match ...".to_string(),
        Expr::Lambda { .. } => "fn(...)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_builtin_macros_and_diagnostics() {
        let src = "fn main():\n    let f = file!()\n    let l = line!()\n    let s = stringify!(1 + 2)\n    warn!(\"heads up\")\n    println(f, l, s)\n";
        let mut module = crate::syntax::parse(src).unwrap();
        let diags = expand_module(&mut module, "demo.mesh");
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].severity, 2);
        assert_eq!(diags[0].message, "heads up");

        let Item::Decl(Decl::Fn(main)) = &module.items[0] else {
            panic!("expected fn main");
        };
        let Stmt::Let { init: f_init, .. } = &main.body.stmts[0] else { panic!() };
        assert!(matches!(f_init, Expr::Literal(LitVal::String(s), _) if s == "demo.mesh"));
        let Stmt::Let { init: l_init, .. } = &main.body.stmts[1] else { panic!() };
        assert!(matches!(l_init, Expr::Literal(LitVal::Int(3), _)));
        let Stmt::Let { init: s_init, .. } = &main.body.stmts[2] else { panic!() };
        assert!(matches!(s_init, Expr::Literal(LitVal::String(s), _) if s == "1 + 2"));
    }

    #[test]
    fn reports_unknown_and_error_macros() {
        let src = "fn main():\n    nope!()\n    error!(\"boom\")\n";
        let mut module = crate::syntax::parse(src).unwrap();
        let diags = expand_module(&mut module, "err.mesh");
        assert_eq!(diags.len(), 2);
        assert_eq!(diags[0].severity, 1);
        assert!(diags[0].message.contains("nope!"));
        assert_eq!(diags[1].severity, 1);
        assert_eq!(diags[1].message, "boom");
    }

    #[test]
    fn expands_macro_on_lvalue() {
        let src = "fn main():\n    @doc(\"Active document\")\n    let doc = \"a\"\n    ident!(doc) = \"b\"\n";
        let mut module = crate::syntax::parse(src).unwrap();
        let diags = expand_module(&mut module, "lval.mesh");
        assert!(diags.is_empty());
        let Item::Decl(Decl::Fn(main)) = &module.items[0] else { panic!() };
        let Stmt::Let { attrs, name, .. } = &main.body.stmts[0] else { panic!() };
        assert_eq!(name, "doc");
        assert_eq!(attrs.len(), 1);
        assert_eq!(attrs[0].name, "doc");
        let Stmt::Assign { target, .. } = &main.body.stmts[1] else { panic!() };
        assert!(matches!(target, Expr::Ident(n, _) if n == "doc"));
    }

    #[test]
    fn runs_user_defined_macro_fn_in_ionvm() {
        let src = "macro fn double(x):\n    return \"(${x}) + (${x})\"\n\nmacro fn check_pos(x):\n    if x == \"0\":\n        return \"@warn:zero passed\"\n    return x\n\nfn main():\n    let a = double!(21)\n    let b = check_pos!(0)\n    println(a, b)\n";
        let mut module = crate::syntax::parse(src).unwrap();
        let diags = expand_module(&mut module, "user_macro.mesh");
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].severity, 2);
        assert_eq!(diags[0].message, "zero passed");
        // macro fn definitions must be stripped from runtime module
        assert_eq!(module.items.len(), 1);
        let Item::Decl(Decl::Fn(main)) = &module.items[0] else { panic!() };
        let Stmt::Let { init, .. } = &main.body.stmts[0] else { panic!() };
        assert!(matches!(init, Expr::Binary { op: BinOp::Add, .. }));
    }
}
