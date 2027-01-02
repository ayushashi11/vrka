//! A walk over every expression and statement below a block, for checks that only read the tree.

use super::cst::*;

/// Calls `fe` on every expression and `fs` on every statement below `block`, outer before inner.
/// `into_lambdas` says whether to look inside lambda bodies.
pub fn block(b: &Block, into_lambdas: bool, fe: &mut dyn FnMut(&Expr), fs: &mut dyn FnMut(&Stmt)) {
    for stmt in &b.stmts {
        fs(stmt);
        match stmt {
            Stmt::Let { init, .. } | Stmt::Const { init, .. } => expr(init, into_lambdas, fe, fs),
            Stmt::Assign { target, val, .. } | Stmt::AugAssign { target, val, .. } => {
                expr(target, into_lambdas, fe, fs);
                expr(val, into_lambdas, fe, fs);
            }
            Stmt::While { cond, body, .. } => {
                expr(cond, into_lambdas, fe, fs);
                block(body, into_lambdas, fe, fs);
            }
            Stmt::Loop { body, .. } => block(body, into_lambdas, fe, fs),
            Stmt::Return { val, .. } => {
                if let Some(v) = val {
                    expr(v, into_lambdas, fe, fs);
                }
            }
            Stmt::Break(_) | Stmt::Continue(_) => {}
            Stmt::Expr(e) => expr(e, into_lambdas, fe, fs),
        }
    }
    if let Some(tail) = &b.tail_expr {
        expr(tail, into_lambdas, fe, fs);
    }
}

pub fn expr(e: &Expr, into_lambdas: bool, fe: &mut dyn FnMut(&Expr), fs: &mut dyn FnMut(&Stmt)) {
    fe(e);
    match e {
        Expr::Literal(..) | Expr::Ident(..) | Expr::Atom(..) | Expr::Receive(_) => {}
        Expr::InterpolatedString(parts, _) => {
            for part in parts {
                if let StringPart::Expr(x) = part {
                    expr(x, into_lambdas, fe, fs);
                }
            }
        }
        Expr::Binary { left, right, .. } => {
            expr(left, into_lambdas, fe, fs);
            expr(right, into_lambdas, fe, fs);
        }
        Expr::Unary { operand, .. } => expr(operand, into_lambdas, fe, fs),
        Expr::Call { callee, args, .. } | Expr::Spawn { callee, args, .. } => {
            expr(callee, into_lambdas, fe, fs);
            for a in args {
                expr(a, into_lambdas, fe, fs);
            }
        }
        Expr::MacroCall { args, .. } => {
            for a in args {
                expr(a, into_lambdas, fe, fs);
            }
        }
        Expr::FieldAccess { base, .. } => expr(base, into_lambdas, fe, fs),
        Expr::Index { base, index, .. } => {
            expr(base, into_lambdas, fe, fs);
            expr(index, into_lambdas, fe, fs);
        }
        Expr::ArrayLit(items, _) | Expr::TupleLit(items, _) => {
            for x in items {
                expr(x, into_lambdas, fe, fs);
            }
        }
        Expr::RecordLit(fields, _) => {
            for (_, x) in fields {
                expr(x, into_lambdas, fe, fs);
            }
        }
        Expr::Block(b) => block(b, into_lambdas, fe, fs),
        Expr::If { cond, then_branch, else_branch, .. } => {
            expr(cond, into_lambdas, fe, fs);
            block(then_branch, into_lambdas, fe, fs);
            if let Some(b) = else_branch {
                block(b, into_lambdas, fe, fs);
            }
        }
        Expr::Match { target, arms, after, .. } => {
            expr(target, into_lambdas, fe, fs);
            for arm in arms {
                expr(&arm.body, into_lambdas, fe, fs);
            }
            if let Some(a) = after {
                expr(&a.0, into_lambdas, fe, fs);
                expr(&a.1, into_lambdas, fe, fs);
            }
        }
        Expr::Send { receiver, message, .. } => {
            expr(receiver, into_lambdas, fe, fs);
            expr(message, into_lambdas, fe, fs);
        }
        Expr::Lambda { body, .. } => {
            if into_lambdas {
                block(body, into_lambdas, fe, fs);
            }
        }
    }
}
