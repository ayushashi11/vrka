use super::ssa::*;
use crate::sema::{ResolvedProgram, ResolvedVar};
use crate::syntax::cst::*;
use crate::syntax::token::Span;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// One declaration of a variable. An inner `let` with the same name is a different variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct VarId(usize);

pub struct LoopCtx {
    pub header_bb: BlockId,
    pub exit_bb: BlockId,
    pub break_bbs: Vec<BlockId>,
}

/// One step into a shared static: a field, or an item whose index is already worked out.
#[derive(Clone)]
enum SharedStep {
    Field(String),
    Index(ValueId),
}

pub struct SsaBuilder<'a> {
    pub resolved: &'a ResolvedProgram,
    pub compiled_name: String,
    pub current_func: SsaFunction,
    pub current_bb: BlockId,
    pub scopes: Vec<HashMap<String, VarId>>,
    pub var_names: Vec<String>,
    pub var_defs: HashMap<BlockId, BTreeMap<VarId, ValueId>>,
    pub loop_stack: Vec<LoopCtx>,
    pub nested_functions: Vec<SsaFunction>,
    pub env_cache: HashMap<Vec<ValueId>, ValueId>,
    /// Lowering the value of a `static`: uses of earlier statics are built in place, not read.
    pub in_static_init: bool,
    /// The bodies of `wait until` being lowered under a hold: the compiled name of the shared
    /// static held, and the local that holds its guard.
    pub held: Vec<(String, String, usize)>,
}

impl<'a> SsaBuilder<'a> {
    pub fn new(
        resolved: &'a ResolvedProgram,
        name: String,
        ret_type: Option<TypeAnn>,
        span: Span,
    ) -> Self {
        let current_func = SsaFunction::new(name.clone(), ret_type, span);
        let entry_bb = current_func.entry_block;
        let mut var_defs = HashMap::new();
        var_defs.insert(entry_bb, BTreeMap::new());

        Self {
            resolved,
            compiled_name: name.clone(),
            current_func,
            current_bb: entry_bb,
            scopes: vec![HashMap::new()],
            var_names: Vec::new(),
            var_defs,
            loop_stack: Vec::new(),
            nested_functions: Vec::new(),
            env_cache: HashMap::new(),
            in_static_init: false,
            held: Vec::new(),
        }
    }

    pub fn build_function_with_nested(
        resolved: &'a ResolvedProgram,
        func_def: &FnDef,
        out_functions: &mut Vec<SsaFunction>,
    ) -> SsaFunction {
        let compiled_name = resolved
            .functions
            .iter()
            .find(|function| function.name == func_def.name && function.span == func_def.span)
            .map(|function| function.compiled_name.clone())
            .unwrap_or_else(|| func_def.name.clone());
        Self::build_function_with_compiled_name(resolved, func_def, compiled_name, out_functions)
    }

    fn build_function_with_compiled_name(
        resolved: &'a ResolvedProgram,
        func_def: &FnDef,
        compiled_name: String,
        out_functions: &mut Vec<SsaFunction>,
    ) -> SsaFunction {
        let mut builder = SsaBuilder::new(
            resolved,
            compiled_name,
            func_def.ret_type.clone(),
            func_def.span,
        );

        // Bind function parameters
        for param in &func_def.params {
            let val = builder
                .current_func
                .new_value(Some(param.name.clone()), param.span);
            builder
                .current_func
                .params
                .push((param.name.clone(), val, param.type_ann.clone()));
            builder.declare_var(&param.name, val);
        }

        if builder.compiled_name == "main" {
            builder.emit_static_inits();
        }

        // Lower function body
        let return_value = builder.lower_block(&func_def.body);

        // Ensure current block has a terminator
        if !builder
            .current_func
            .block(builder.current_bb)
            .is_terminated()
        {
            builder
                .current_func
                .block_mut(builder.current_bb)
                .terminator = SsaTerminator::Return(return_value, func_def.body.span);
        }

        out_functions.extend(builder.nested_functions);
        builder.current_func
    }

    pub fn build_function(resolved: &'a ResolvedProgram, func_def: &FnDef) -> SsaFunction {
        let mut extra = Vec::new();
        Self::build_function_with_nested(resolved, func_def, &mut extra)
    }

    fn declare_var(&mut self, name: &str, val: ValueId) {
        let var = VarId(self.var_names.len());
        self.var_names.push(name.to_string());
        self.scopes
            .last_mut()
            .expect("function scope")
            .insert(name.to_string(), var);
        self.set_var(var, val);
    }

    fn lookup_var(&self, name: &str) -> Option<VarId> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
    }

    fn set_var(&mut self, var: VarId, val: ValueId) {
        self.var_defs
            .entry(self.current_bb)
            .or_default()
            .insert(var, val);
    }

    fn get_var(&self, name: &str) -> Option<ValueId> {
        let var = self.lookup_var(name)?;
        self.var_defs
            .get(&self.current_bb)
            .and_then(|defs| defs.get(&var).copied())
    }

    /// Assign to a local, or store through the closure environment for a captured variable.
    /// Captured variables are reloaded on every read, so there is no local copy to update.
    fn assign_var(&mut self, name: &str, target_span: Span, val: ValueId, span: Span) {
        if let Some(var) = self.lookup_var(name) {
            self.set_var(var, val);
        } else if let Some(ResolvedVar::Upvalue { upvalue_index, .. }) =
            self.resolved.var_resolutions.get(&target_span)
        {
            self.emit_void_inst(
                SsaOp::StoreUpvalue {
                    index: *upvalue_index,
                    val,
                },
                span,
            );
        }
    }

    fn goto(&mut self, from: BlockId, to: BlockId, span: Span) {
        self.current_func.block_mut(from).terminator = SsaTerminator::Goto(to, span);
        self.current_func.block_mut(to).predecessors.push(from);
    }

    /// Define the variables visible at `join_bb`, adding a phi for each variable of
    /// `scope_bb` whose value differs between the predecessors.
    fn join_vars(&mut self, scope_bb: BlockId, preds: &[BlockId], join_bb: BlockId, span: Span) {
        let mut defs = self.var_defs[&scope_bb].clone();
        for (var, def) in defs.iter_mut() {
            let incoming: Vec<(BlockId, ValueId)> = preds
                .iter()
                .map(|pred| (*pred, self.var_defs[pred][var]))
                .collect();
            let Some(&(_, first)) = incoming.first() else {
                continue;
            };
            *def = if incoming.iter().all(|(_, val)| *val == first) {
                first
            } else {
                let name = self.var_names[var.0].clone();
                let dst = self.current_func.new_value(Some(name), span);
                self.current_func.block_mut(join_bb).phis.push(Phi {
                    dst,
                    incoming,
                    span,
                });
                dst
            };
        }
        self.var_defs.insert(join_bb, defs);
    }

    /// Enter a loop header, creating a phi value for each variable the loop may assign.
    /// `finish_loop_header` adds the phis once every back edge is known.
    fn begin_loop_header(
        &mut self,
        pre_loop_bb: BlockId,
        header_bb: BlockId,
        assigned: &BTreeSet<VarId>,
        span: Span,
    ) -> Vec<(VarId, ValueId)> {
        self.goto(pre_loop_bb, header_bb, span);
        let mut defs = self.var_defs[&pre_loop_bb].clone();
        let mut phis = Vec::new();
        for var in assigned {
            if let Some(def) = defs.get_mut(var) {
                let name = self.var_names[var.0].clone();
                *def = self.current_func.new_value(Some(name), span);
                phis.push((*var, *def));
            }
        }
        self.var_defs.insert(header_bb, defs);
        self.current_bb = header_bb;
        phis
    }

    fn finish_loop_header(&mut self, header_bb: BlockId, phis: Vec<(VarId, ValueId)>, span: Span) {
        let preds = self.current_func.block(header_bb).predecessors.clone();
        for (var, dst) in phis {
            let incoming = preds
                .iter()
                .map(|pred| (*pred, self.var_defs[pred][&var]))
                .collect();
            self.current_func.block_mut(header_bb).phis.push(Phi {
                dst,
                incoming,
                span,
            });
        }
    }

    /// Lower a loop body in the current block, returning the blocks that `break` out of it.
    fn lower_loop_body(
        &mut self,
        body: &Block,
        header_bb: BlockId,
        exit_bb: BlockId,
        span: Span,
    ) -> Vec<BlockId> {
        self.loop_stack.push(LoopCtx {
            header_bb,
            exit_bb,
            break_bbs: Vec::new(),
        });
        let outer_envs = self.env_cache.clone();
        self.lower_block(body);
        self.env_cache = outer_envs;
        let loop_ctx = self.loop_stack.pop().unwrap();

        if !self.current_func.block(self.current_bb).is_terminated() {
            self.goto(self.current_bb, header_bb, span);
        }
        loop_ctx.break_bbs
    }

    /// `receive:` with arms, as a loop over the mailbox (IonVM's `recv_*` instructions):
    ///
    /// ```text
    ///       recv_start
    /// loop: if not recv_has: goto wait
    ///       m = recv_peek
    ///       match m: arm => recv_take; body; goto exit    (no arm fits: goto skip)
    /// skip: recv_next; goto loop
    /// wait: if recv_wait(after): after body; goto exit
    ///       goto loop
    /// ```
    /// Nothing on the way round the loop assigns a variable, so the loop needs no phis.
    fn lower_selective_receive(&mut self, arms: &[MatchArm], after: Option<&(Expr, Expr)>, span: Span) -> ValueId {
        // The `after` time is worked out once, before the first look.
        let after_ms = after.map(|(ms, _)| self.lower_expr(ms));
        self.emit_void_inst(SsaOp::RecvStart, span);
        let pre_bb = self.current_bb;
        let defs = self.var_defs[&pre_bb].clone();
        let loop_bb = self.new_block("recv_loop");
        let peek_bb = self.new_block("recv_peek");
        let skip_bb = self.new_block("recv_skip");
        let wait_bb = self.new_block("recv_wait");
        let exit_bb = self.new_block("recv_exit");
        for bb in [loop_bb, peek_bb, skip_bb, wait_bb] {
            self.var_defs.insert(bb, defs.clone());
        }
        self.goto(pre_bb, loop_bb, span);

        self.current_bb = loop_bb;
        let has = self.emit_inst(SsaOp::RecvHas, None, span);
        self.current_func.block_mut(loop_bb).terminator =
            SsaTerminator::Branch { cond: has, then_bb: peek_bb, else_bb: wait_bb, span };
        self.current_func.block_mut(peek_bb).predecessors.push(loop_bb);
        self.current_func.block_mut(wait_bb).predecessors.push(loop_bb);

        self.current_bb = peek_bb;
        let message = self.emit_inst(SsaOp::RecvPeek, Some("message".to_string()), span);
        let mut ssa_arms = Vec::new();
        let mut results = Vec::new();
        let outer_envs = self.env_cache.clone();
        for arm in arms {
            let arm_bb = self.new_block("recv_arm");
            self.current_func.block_mut(arm_bb).predecessors.push(peek_bb);
            self.var_defs.insert(arm_bb, defs.clone());
            self.current_bb = arm_bb;
            self.scopes.push(HashMap::new());
            let mut bindings = Vec::new();
            self.collect_pattern_bindings_into_ssa(&arm.pattern, &mut bindings);
            ssa_arms.push(SsaMatchArm { pattern: arm.pattern.clone(), target_bb: arm_bb, bindings });
            self.emit_void_inst(SsaOp::RecvTake, span);
            let result = self.lower_expr(&arm.body);
            self.scopes.pop();
            self.env_cache = outer_envs.clone();
            let end_bb = self.current_bb;
            if !self.current_func.block(end_bb).is_terminated() {
                self.goto(end_bb, exit_bb, span);
                results.push((end_bb, result));
            }
        }
        self.current_func.block_mut(skip_bb).predecessors.push(peek_bb);
        self.current_func.block_mut(peek_bb).terminator =
            SsaTerminator::Match { target: message, arms: ssa_arms, default_bb: skip_bb, selective: true, exhaustive: false, span };
        self.current_bb = skip_bb;
        self.emit_void_inst(SsaOp::RecvNext, span);
        self.goto(skip_bb, loop_bb, span);

        self.current_bb = wait_bb;
        let timed_out = self.emit_inst(SsaOp::RecvWait(after_ms), None, span);
        let again_bb = self.new_block("recv_again");
        self.var_defs.insert(again_bb, defs.clone());
        self.current_func.block_mut(again_bb).predecessors.push(wait_bb);
        self.current_bb = again_bb;
        self.goto(again_bb, loop_bb, span);
        match after {
            Some((_, body)) => {
                let after_bb = self.new_block("recv_after");
                self.var_defs.insert(after_bb, defs.clone());
                self.current_func.block_mut(after_bb).predecessors.push(wait_bb);
                self.current_func.block_mut(wait_bb).terminator =
                    SsaTerminator::Branch { cond: timed_out, then_bb: after_bb, else_bb: again_bb, span };
                self.current_bb = after_bb;
                self.scopes.push(HashMap::new());
                let result = self.lower_expr(body);
                self.scopes.pop();
                self.env_cache = outer_envs.clone();
                let end_bb = self.current_bb;
                if !self.current_func.block(end_bb).is_terminated() {
                    self.goto(end_bb, exit_bb, span);
                    results.push((end_bb, result));
                }
            }
            // Without `after`, the wait never times out.
            None => self.goto(wait_bb, again_bb, span),
        }
        // `goto` pushed a second edge into `again_bb` above; keep one.
        self.current_func.block_mut(again_bb).predecessors.dedup();

        let exits = self.current_func.block(exit_bb).predecessors.clone();
        if exits.is_empty() {
            // Every arm returned: nothing comes after the receive.
            self.current_func.block_mut(exit_bb).terminator = SsaTerminator::Unreachable(span);
        }
        self.join_vars(pre_bb, &exits, exit_bb, span);
        self.current_bb = exit_bb;
        if results.is_empty() {
            let val = self.current_func.new_value(None, span);
            self.current_func.const_values.insert(val, LitVal::Unit);
            return val;
        }
        let dst = self.current_func.new_value(Some("received".to_string()), span);
        self.current_func.block_mut(exit_bb).phis.push(Phi { dst, incoming: results, span });
        dst
    }

    fn new_block(&mut self, label: impl Into<String>) -> BlockId {
        let id = self.current_func.new_block(label);
        self.var_defs.insert(id, BTreeMap::new());
        id
    }

    fn emit_inst(&mut self, op: SsaOp, name: Option<String>, span: Span) -> ValueId {
        let dst = self.current_func.new_value(name, span);
        self.current_func
            .block_mut(self.current_bb)
            .instructions
            .push(SsaInst {
                dst: Some(dst),
                op,
                span,
            });
        dst
    }

    fn emit_void_inst(&mut self, op: SsaOp, span: Span) {
        self.current_func
            .block_mut(self.current_bb)
            .instructions
            .push(SsaInst {
                dst: None,
                op,
                span,
            });
    }

    pub fn lower_block(&mut self, block: &Block) -> Option<ValueId> {
        self.scopes.push(HashMap::new());
        let result = self.lower_block_contents(block);
        self.scopes.pop();
        result
    }

    fn lower_block_contents(&mut self, block: &Block) -> Option<ValueId> {
        for stmt in &block.stmts {
            self.lower_stmt(stmt);
            if self.current_func.block(self.current_bb).is_terminated() {
                break;
            }
        }

        if let Some(tail) = &block.tail_expr {
            if !self.current_func.block(self.current_bb).is_terminated() {
                return Some(self.lower_expr(tail));
            }
        }

        None
    }

    /// The value of the static that the name at `span` refers to.
    fn static_init(&self, span: Span) -> Option<(String, Expr)> {
        match self.resolved.var_resolutions.get(&span) {
            Some(ResolvedVar::Global { name, .. }) => {
                self.resolved.statics.get(name).map(|init| (name.clone(), init.clone()))
            }
            _ => None,
        }
    }

    /// A read of the static `name`: the process's own mutable instance (made from the frozen
    /// template on its first read and kept), or for a `static const` the one shared frozen value.
    /// Inside the value of another static it is built in place instead.
    fn lower_static_use(&mut self, name: &str, init: &Expr, span: Span) -> ValueId {
        if self.in_static_init {
            return self.lower_expr(init);
        }
        if self.resolved.shared_statics.contains(name) {
            // A read of a `shared static` is a snapshot of its cell: a frozen value.
            let key = self.str_const(name, span);
            let cell = self.call_builtin("shared_static", vec![key], span);
            return self.call_builtin("cell_get", vec![cell], span);
        }
        let getter = if self.resolved.frozen_statics.contains(name) { "static_get_frozen" } else { "static_get" };
        let callee = self.emit_inst(SsaOp::GlobalRef(getter.to_string()), None, span);
        let key = self.current_func.new_value(None, span);
        self.current_func.const_values.insert(key, LitVal::String(name.to_string()));
        self.emit_inst(SsaOp::Call { callee, args: vec![key] }, None, span)
    }

    fn str_const(&mut self, text: &str, span: Span) -> ValueId {
        let key = self.current_func.new_value(None, span);
        self.current_func.const_values.insert(key, LitVal::String(text.to_string()));
        key
    }

    fn call_builtin(&mut self, name: &str, args: Vec<ValueId>, span: Span) -> ValueId {
        let callee = self.emit_inst(SsaOp::GlobalRef(name.to_string()), None, span);
        self.emit_inst(SsaOp::Call { callee, args }, None, span)
    }

    /// The `shared static`s a `wait until` condition reads, in the order they are locked (by
    /// name, so two waiters never lock in opposite orders).
    fn shared_in_cond(&self, cond: &Expr) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        crate::syntax::walk::expr(cond, false, &mut |e| {
            if let Some(n) = self.shared_root(e) {
                if !found.contains(&n) {
                    found.push(n);
                }
            }
        }, &mut |_| {});
        found.sort();
        found
    }

    fn nil_value(&mut self, span: Span) -> ValueId {
        let v = self.current_func.new_value(None, span);
        self.current_func.const_values.insert(v, LitVal::Nil);
        v
    }

    fn int_value(&mut self, n: i64, span: Span) -> ValueId {
        let v = self.current_func.new_value(None, span);
        self.current_func.const_values.insert(v, LitVal::Int(n));
        v
    }

    /// The guard of the `i`th held static, out of the array that `__wait_hold` made.
    fn held_guard(&mut self, guards: ValueId, i: usize, span: Span) -> ValueId {
        let index = self.int_value(i as i64, span);
        self.emit_inst(SsaOp::Index { base: guards, index }, None, span)
    }

    /// `__wait_hold(cond)`, `__wait_drop(h, cond)`, `__wait_body(h, cond)`, `__wait_end(h, cond)`:
    /// the hold that makes the check of a `wait until` and its block one step. `h` is an array of
    /// the guards of every shared static the condition reads. They do nothing if it reads none.
    fn lower_wait_marker(&mut self, marker: &str, args: &[Expr], span: Span) -> ValueId {
        let cond = args.last().expect("a wait marker names its condition");
        let names = self.shared_in_cond(cond);
        if names.is_empty() {
            return if marker == "__wait_hold" {
                self.emit_inst(SsaOp::ArrayLit(Vec::new()), None, span)
            } else {
                self.nil_value(span)
            };
        }
        match marker {
            "__wait_hold" => {
                let mut guards = Vec::new();
                for name in &names {
                    let key = self.str_const(name, span);
                    let cell = self.call_builtin("shared_static", vec![key], span);
                    guards.push(self.call_builtin("cell_lock", vec![cell], span));
                }
                self.emit_inst(SsaOp::ArrayLit(guards), None, span)
            }
            "__wait_body" => {
                let Expr::Ident(var, _) = &args[0] else { unreachable!("the hold is a local") };
                for (i, name) in names.into_iter().enumerate() {
                    self.held.push((name, var.clone(), i));
                }
                self.nil_value(span)
            }
            _ => {
                if marker == "__wait_end" {
                    for _ in &names {
                        self.held.pop();
                    }
                }
                let guards = self.lower_expr(&args[0]);
                for i in 0..names.len() {
                    let guard = self.held_guard(guards, i, span);
                    self.call_builtin("cell_release", vec![guard], span);
                }
                self.nil_value(span)
            }
        }
    }

    /// The compiled name of the `shared static` that `expr` itself names (`X` or `m.X`).
    fn shared_root(&self, expr: &Expr) -> Option<String> {
        if !matches!(expr, Expr::Ident(..) | Expr::FieldAccess { .. }) {
            return None;
        }
        match self.resolved.var_resolutions.get(&expr.span()) {
            Some(ResolvedVar::Global { name, .. }) if self.resolved.shared_statics.contains(name) => Some(name.clone()),
            _ => None,
        }
    }

    /// Whether `expr` is a shared static or a field or item inside one.
    fn is_shared_target(&self, expr: &Expr) -> bool {
        if self.shared_root(expr).is_some() {
            return true;
        }
        match expr {
            Expr::FieldAccess { base, .. } | Expr::Index { base, .. } => self.is_shared_target(base),
            _ => false,
        }
    }

    fn shared_path(&mut self, expr: &Expr, steps: &mut Vec<SharedStep>) -> Option<String> {
        if let Some(name) = self.shared_root(expr) {
            return Some(name);
        }
        match expr {
            Expr::FieldAccess { base, field, .. } => {
                let root = self.shared_path(base, steps)?;
                steps.push(SharedStep::Field(field.clone()));
                Some(root)
            }
            Expr::Index { base, index, .. } => {
                let root = self.shared_path(base, steps)?;
                let index = self.lower_expr(index);
                steps.push(SharedStep::Index(index));
                Some(root)
            }
            _ => None,
        }
    }

    /// The edit of a change to a shared static, done on a private copy: `snap` is the frozen
    /// snapshot, the result is the value to store.
    fn apply_shared_edit(&mut self, snap: ValueId, steps: &[SharedStep], op: Option<BinOp>, rhs: ValueId, span: Span) -> ValueId {
        let Some((last, inner)) = steps.split_last() else {
            return match op {
                Some(op) => self.emit_inst(SsaOp::Binary(op, snap, rhs), None, span),
                None => rhs,
            };
        };
        let copy = self.call_builtin("thaw", vec![snap], span);
        let mut cur = copy;
        for step in inner {
            cur = match step {
                SharedStep::Field(field) => {
                    self.emit_inst(SsaOp::FieldAccess { base: cur, field: field.clone() }, Some(field.clone()), span)
                }
                SharedStep::Index(index) => self.emit_inst(SsaOp::Index { base: cur, index: *index }, None, span),
            };
        }
        match last {
            SharedStep::Field(field) => {
                let new = match op {
                    Some(op) => {
                        let old = self.emit_inst(SsaOp::FieldAccess { base: cur, field: field.clone() }, Some(field.clone()), span);
                        self.emit_inst(SsaOp::Binary(op, old, rhs), None, span)
                    }
                    None => rhs,
                };
                self.emit_void_inst(SsaOp::StoreField { base: cur, field: field.clone(), val: new }, span);
            }
            SharedStep::Index(index) => {
                let new = match op {
                    Some(op) => {
                        let old = self.emit_inst(SsaOp::Index { base: cur, index: *index }, None, span);
                        self.emit_inst(SsaOp::Binary(op, old, rhs), None, span)
                    }
                    None => rhs,
                };
                self.emit_void_inst(SsaOp::StoreIndex { base: cur, index: *index, val: new }, span);
            }
        }
        copy
    }

    /// `X.a.b = v`, `X.n += 1` and `X = v` on a `shared static` X. By default the change runs once,
    /// holding the cell: a writer that finds it held parks on the cell's signal, and one that dies
    /// frees it. The right-hand side and the indexes are worked out before, so no user code and no
    /// other lock is taken while it is held. With `optimistic` the change is made on a copy of a
    /// snapshot and stored by compare-and-swap, and runs again if another writer got in first.
    /// `false` if the target is not a shared static.
    fn lower_shared_assign(&mut self, target: &Expr, op: Option<BinOp>, val: &Expr, optimistic: bool, span: Span) -> bool {
        if !self.is_shared_target(target) {
            return false;
        }
        let rhs = self.lower_expr(val);
        let mut steps = Vec::new();
        let name = self.shared_path(target, &mut steps).expect("checked above");
        let key = self.str_const(&name, span);
        // Inside the block of a `wait until` that holds this static: the hold is ours already.
        if let Some((var, at)) = self.held.iter().rev().find(|(n, _, _)| *n == name).map(|(_, v, i)| (v.clone(), *i)) {
            let guards = self.get_var(&var).expect("the hold of a wait until is a local");
            let guard = self.held_guard(guards, at, span);
            let snap = self.call_builtin("cell_read", vec![guard], span);
            let new = self.apply_shared_edit(snap, &steps, op, rhs, span);
            self.call_builtin("cell_store", vec![guard, new], span);
            return true;
        }
        if !optimistic {
            let cell = self.call_builtin("shared_static", vec![key], span);
            let guard = self.call_builtin("cell_lock", vec![cell], span);
            let snap = self.call_builtin("cell_read", vec![guard], span);
            let new = self.apply_shared_edit(snap, &steps, op, rhs, span);
            self.call_builtin("cell_unlock", vec![guard, new], span);
            return true;
        }
        let before = self.current_bb;
        let retry = self.new_block("cas_retry");
        let done = self.new_block("cas_done");
        let defs = self.var_defs[&before].clone();
        self.var_defs.insert(retry, defs.clone());
        self.var_defs.insert(done, defs);
        self.goto(before, retry, span);
        self.current_bb = retry;
        let cell = self.call_builtin("shared_static", vec![key], span);
        let snap = self.call_builtin("cell_get", vec![cell], span);
        let new = self.apply_shared_edit(snap, &steps, op, rhs, span);
        let stored = self.call_builtin("cell_swap_if", vec![cell, snap, new], span);
        // Lost: if another writer changed the value, run again at once (it made progress). If the
        // cell is held by an `exclusive` writer, park until it is released instead of spinning.
        let waiting = self.new_block("cas_wait");
        self.var_defs.insert(waiting, self.var_defs[&before].clone());
        self.current_func.block_mut(retry).terminator =
            SsaTerminator::Branch { cond: stored, then_bb: done, else_bb: waiting, span };
        self.current_func.block_mut(done).predecessors.push(retry);
        self.current_func.block_mut(waiting).predecessors.push(retry);
        self.current_bb = waiting;
        self.call_builtin("cell_wait_free", vec![cell], span);
        self.goto(waiting, retry, span);
        self.current_bb = done;
        true
    }

    /// Start-up code of the program: freeze every static once, before anything runs.
    fn emit_static_inits(&mut self) {
        let mut statics: Vec<(String, Expr)> =
            self.resolved.statics.iter().map(|(name, init)| (name.clone(), init.clone())).collect();
        statics.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, init) in statics {
            let span = init.span();
            self.in_static_init = true;
            let value = self.lower_expr(&init);
            self.in_static_init = false;
            let init_fn = if self.resolved.shared_statics.contains(&name) { "shared_static_init" } else { "static_init" };
            let key = self.str_const(&name, span);
            self.call_builtin(init_fn, vec![key, value], span);
        }
    }

    pub fn lower_stmt(&mut self, stmt: &Stmt) {
        if self.current_func.block(self.current_bb).is_terminated() {
            return;
        }

        match stmt {
            Stmt::Const { is_static: true, .. } => {}
            Stmt::Let { name, init, .. } | Stmt::Const { name, init, .. } => {
                let val = self.lower_expr(init);
                self.declare_var(name, val);
            }
            Stmt::Assign { target, val, span, optimistic } => {
                if self.lower_shared_assign(target, None, val, *optimistic, *span) {
                    return;
                }
                let rhs_val = self.lower_expr(val);
                match target {
                    Expr::Ident(name, target_span) => {
                        self.assign_var(name, *target_span, rhs_val, *span);
                    }
                    Expr::FieldAccess { base, field, .. } => {
                        let base_val = self.lower_expr(base);
                        self.emit_void_inst(
                            SsaOp::StoreField {
                                base: base_val,
                                field: field.clone(),
                                val: rhs_val,
                            },
                            *span,
                        );
                    }
                    Expr::Index { base, index, .. } => {
                        let base_val = self.lower_expr(base);
                        let idx_val = self.lower_expr(index);
                        self.emit_void_inst(
                            SsaOp::StoreIndex {
                                base: base_val,
                                index: idx_val,
                                val: rhs_val,
                            },
                            *span,
                        );
                    }
                    _ => {}
                }
            }
            Stmt::AugAssign {
                target,
                op,
                val,
                span,
                optimistic,
            } => {
                if self.lower_shared_assign(target, Some(*op), val, *optimistic, *span) {
                    return;
                }
                let rhs_val = self.lower_expr(val);
                match target {
                    Expr::Ident(name, target_span) => {
                        let old_val = self.lower_expr(&Expr::Ident(name.clone(), *target_span));
                        let new_val = self.emit_inst(
                            SsaOp::Binary(*op, old_val, rhs_val),
                            Some(name.clone()),
                            *span,
                        );
                        self.assign_var(name, *target_span, new_val, *span);
                    }
                    Expr::FieldAccess { base, field, .. } => {
                        let base_val = self.lower_expr(base);
                        let old_val = self.emit_inst(
                            SsaOp::FieldAccess {
                                base: base_val,
                                field: field.clone(),
                            },
                            Some(field.clone()),
                            *span,
                        );
                        let new_val = self.emit_inst(
                            SsaOp::Binary(*op, old_val, rhs_val),
                            Some(field.clone()),
                            *span,
                        );
                        self.emit_void_inst(
                            SsaOp::StoreField {
                                base: base_val,
                                field: field.clone(),
                                val: new_val,
                            },
                            *span,
                        );
                    }
                    Expr::Index { base, index, .. } => {
                        let base_val = self.lower_expr(base);
                        let idx_val = self.lower_expr(index);
                        let old_val = self.emit_inst(
                            SsaOp::Index {
                                base: base_val,
                                index: idx_val,
                            },
                            None,
                            *span,
                        );
                        let new_val =
                            self.emit_inst(SsaOp::Binary(*op, old_val, rhs_val), None, *span);
                        self.emit_void_inst(
                            SsaOp::StoreIndex {
                                base: base_val,
                                index: idx_val,
                                val: new_val,
                            },
                            *span,
                        );
                    }
                    _ => {}
                }
            }
            Stmt::While { cond, body, span } => {
                let pre_loop_bb = self.current_bb;
                let header_bb = self.new_block("while_hdr");
                let body_bb = self.new_block("while_body");
                let exit_bb = self.new_block("while_exit");

                let mut assigned = self.collect_assigned_vars_in_block(body);
                self.collect_assigned_vars_in_expr(cond, &mut assigned);
                let phis = self.begin_loop_header(pre_loop_bb, header_bb, &assigned, *span);

                // Lowering the condition may add blocks, so it can end outside header_bb
                let cond_val = self.lower_expr(cond);
                let cond_end_bb = self.current_bb;
                let cond_defs = self.var_defs[&cond_end_bb].clone();

                // Lower loop body in body_bb
                self.current_func
                    .block_mut(body_bb)
                    .predecessors
                    .push(cond_end_bb);
                self.var_defs.insert(body_bb, cond_defs.clone());
                self.current_bb = body_bb;
                let mut exits = self.lower_loop_body(body, header_bb, exit_bb, *span);
                self.finish_loop_header(header_bb, phis, *span);

                // With a `break`, the exit joins several edges. Give the condition its own
                // block on that edge, because a branch has nowhere to put phi moves.
                let else_bb = if exits.is_empty() {
                    self.current_func
                        .block_mut(exit_bb)
                        .predecessors
                        .push(cond_end_bb);
                    exits.push(cond_end_bb);
                    exit_bb
                } else {
                    let done_bb = self.new_block("while_done");
                    self.current_func
                        .block_mut(done_bb)
                        .predecessors
                        .push(cond_end_bb);
                    self.var_defs.insert(done_bb, cond_defs);
                    self.goto(done_bb, exit_bb, *span);
                    exits.push(done_bb);
                    done_bb
                };
                self.current_func.block_mut(cond_end_bb).terminator = SsaTerminator::Branch {
                    cond: cond_val,
                    then_bb: body_bb,
                    else_bb,
                    span: *span,
                };

                self.join_vars(header_bb, &exits, exit_bb, *span);
                self.current_bb = exit_bb;
            }
            Stmt::Loop { body, span } => {
                let pre_loop_bb = self.current_bb;
                let body_bb = self.new_block("loop_body");
                let exit_bb = self.new_block("loop_exit");

                let assigned = self.collect_assigned_vars_in_block(body);
                let phis = self.begin_loop_header(pre_loop_bb, body_bb, &assigned, *span);
                let exits = self.lower_loop_body(body, body_bb, exit_bb, *span);
                self.finish_loop_header(body_bb, phis, *span);

                self.join_vars(pre_loop_bb, &exits, exit_bb, *span);
                self.current_bb = exit_bb;
            }
            Stmt::Break(span) => {
                if let Some(ctx) = self.loop_stack.last_mut() {
                    let exit_bb = ctx.exit_bb;
                    ctx.break_bbs.push(self.current_bb);
                    self.goto(self.current_bb, exit_bb, *span);
                }
            }
            Stmt::Continue(span) => {
                if let Some(ctx) = self.loop_stack.last() {
                    let header_bb = ctx.header_bb;
                    self.goto(self.current_bb, header_bb, *span);
                }
            }
            Stmt::Return { val, span } => {
                let ret_val = val.as_ref().map(|v| self.lower_expr(v));
                self.current_func.block_mut(self.current_bb).terminator =
                    SsaTerminator::Return(ret_val, *span);
            }
            Stmt::Expr(e) => {
                self.lower_expr(e);
            }
        }
    }

    pub fn lower_expr(&mut self, expr: &Expr) -> ValueId {
        let span = expr.span();
        match expr {
            Expr::Literal(lit, _) => {
                let val = self.current_func.new_value(None, span);
                self.current_func.const_values.insert(val, lit.clone());
                val
            }
            Expr::InterpolatedString(parts, _) => {
                let mut part_vals = Vec::new();
                for part in parts {
                    match part {
                        crate::syntax::cst::StringPart::Literal(s) => {
                            part_vals.push(crate::mir::ssa::StringPartValue::Literal(s.clone()));
                        }
                        crate::syntax::cst::StringPart::Expr(e) => {
                            let v = self.lower_expr(e);
                            part_vals.push(crate::mir::ssa::StringPartValue::Value(v));
                        }
                    }
                }
                self.emit_inst(SsaOp::BuildString(part_vals), None, span)
            }
            Expr::Ident(name, _) => {
                if matches!(
                    self.resolved.var_resolutions.get(&span),
                    Some(ResolvedVar::This { .. })
                ) {
                    return self.emit_inst(SsaOp::This, Some(name.clone()), span);
                }
                if let Some(val) = self.get_var(name) {
                    val
                } else if let Some((compiled, init)) = self.static_init(span) {
                    self.lower_static_use(&compiled, &init, span)
                } else if let Some(lit) = match self.resolved.var_resolutions.get(&span) {
                    Some(ResolvedVar::Global { name: compiled, .. }) => {
                        self.resolved.top_level_consts.get(compiled)
                    }
                    _ => None,
                } {
                    let val = self.current_func.new_value(Some(name.clone()), span);
                    self.current_func.const_values.insert(val, lit.clone());
                    val
                } else if let Some(res) = self.resolved.var_resolutions.get(&span) {
                    match res {
                        ResolvedVar::Upvalue { upvalue_index, .. } => {
                            self.emit_inst(SsaOp::Upvalue(*upvalue_index), Some(name.clone()), span)
                        }
                        ResolvedVar::Global { name, .. } => {
                            self.emit_inst(SsaOp::GlobalRef(name.clone()), Some(name.clone()), span)
                        }
                        ResolvedVar::This { .. } => {
                            self.emit_inst(SsaOp::This, Some(name.clone()), span)
                        }
                        ResolvedVar::EnumVariant { variant_name, .. } => self.emit_inst(
                            SsaOp::Atom(variant_name.clone()),
                            Some(variant_name.clone()),
                            span,
                        ),
                        _ => {
                            self.emit_inst(SsaOp::GlobalRef(name.clone()), Some(name.clone()), span)
                        }
                    }
                } else {
                    self.emit_inst(SsaOp::GlobalRef(name.clone()), Some(name.clone()), span)
                }
            }
            Expr::Atom(name, _) => {
                let raw_name = name.strip_prefix(':').unwrap_or(name);
                if let Some(ResolvedVar::EnumVariant {
                    enum_name: Some(enum_name),
                    variant_name,
                    ..
                }) = self.resolved.var_resolutions.get(&span)
                {
                    return self.emit_inst(
                        SsaOp::MakeEnum {
                            enum_name: enum_name.clone(),
                            variant_name: variant_name.clone(),
                            args: Vec::new(),
                        },
                        Some(format!("{}::{}", enum_name, variant_name)),
                        span,
                    );
                }
                self.emit_inst(
                    SsaOp::Atom(raw_name.to_string()),
                    Some(raw_name.to_string()),
                    span,
                )
            }
            Expr::Binary {
                op, left, right, ..
            } => {
                let l_val = self.lower_expr(left);
                let r_val = self.lower_expr(right);
                if let (Some(l_lit), Some(r_lit)) = (
                    self.current_func.const_values.get(&l_val).cloned(),
                    self.current_func.const_values.get(&r_val).cloned(),
                ) {
                    if let Some(folded) = eval_binary_const(*op, &l_lit, &r_lit) {
                        let dst = self.current_func.new_value(None, span);
                        self.current_func.const_values.insert(dst, folded);
                        return dst;
                    }
                }
                self.emit_inst(SsaOp::Binary(*op, l_val, r_val), None, span)
            }
            Expr::Unary { op, operand, .. } => {
                let val = self.lower_expr(operand);
                if let Some(lit) = self.current_func.const_values.get(&val).cloned() {
                    if let Some(folded) = eval_unary_const(*op, &lit) {
                        let dst = self.current_func.new_value(None, span);
                        self.current_func.const_values.insert(dst, folded);
                        return dst;
                    }
                }
                self.emit_inst(SsaOp::Unary(*op, val), None, span)
            }
            Expr::Call { callee, args, .. } => {
                if let Expr::Ident(marker, _) = callee.as_ref() {
                    if marker.starts_with("__wait_") {
                        return self.lower_wait_marker(marker, args, span);
                    }
                }
                if let Expr::Atom(_, variant_span) | Expr::FieldAccess { span: variant_span, .. } =
                    callee.as_ref()
                {
                    if let Some(ResolvedVar::EnumVariant {
                        enum_name: Some(enum_name),
                        variant_name,
                        ..
                    }) = self.resolved.var_resolutions.get(variant_span)
                    {
                        let arg_vals: Vec<ValueId> =
                            args.iter().map(|arg| self.lower_expr(arg)).collect();
                        return self.emit_inst(
                            SsaOp::MakeEnum {
                                enum_name: enum_name.clone(),
                                variant_name: variant_name.clone(),
                                args: arg_vals,
                            },
                            Some(format!("{}::{}", enum_name, variant_name)),
                            span,
                        );
                    }
                }
                if let Expr::Ident(_, callee_span) | Expr::FieldAccess { span: callee_span, .. } =
                    callee.as_ref()
                {
                    if let Some(ResolvedVar::Global { name, .. }) =
                        self.resolved.var_resolutions.get(callee_span)
                    {
                        if let Some(struct_def) = self
                            .resolved
                            .structs
                            .iter()
                            .find(|s| s.compiled_name == *name)
                        {
                            let arg_vals: Vec<ValueId> =
                                args.iter().map(|arg| self.lower_expr(arg)).collect();
                            return self.emit_inst(
                                SsaOp::NewObject {
                                    name: struct_def.name.clone(),
                                    prototype: struct_def.compiled_name.clone(),
                                    fields: struct_def
                                        .fields
                                        .iter()
                                        .map(|field| (field.name.clone(), field.type_ann.clone()))
                                        .collect(),
                                    args: arg_vals,
                                },
                                None,
                                span,
                            );
                        }
                    }
                }
                let callee_val = self.lower_expr(callee);
                let arg_vals: Vec<ValueId> = args.iter().map(|a| self.lower_expr(a)).collect();
                self.emit_inst(
                    SsaOp::Call {
                        callee: callee_val,
                        args: arg_vals,
                    },
                    None,
                    span,
                )
            }
            Expr::FieldAccess { base, field, .. } => {
                if let Some(ResolvedVar::QualifiedGlobal { path, .. }) =
                    self.resolved.var_resolutions.get(&span)
                {
                    self.emit_inst(
                        SsaOp::QualifiedGlobal(path.clone()),
                        Some(field.clone()),
                        span,
                    )
                } else if let Some(ResolvedVar::Global { name, .. }) =
                    self.resolved.var_resolutions.get(&span)
                {
                    // `module.name`
                    if let Some(init) = self.resolved.statics.get(name).cloned() {
                        let compiled = name.clone();
                        self.lower_static_use(&compiled, &init, span)
                    } else if let Some(lit) = self.resolved.top_level_consts.get(name) {
                        let val = self.current_func.new_value(Some(field.clone()), span);
                        self.current_func.const_values.insert(val, lit.clone());
                        val
                    } else {
                        self.emit_inst(SsaOp::GlobalRef(name.clone()), Some(field.clone()), span)
                    }
                } else if let Some(ResolvedVar::EnumVariant {
                    enum_name: Some(enum_name),
                    variant_name,
                    ..
                }) = self.resolved.var_resolutions.get(&span)
                {
                    // `Enum.Variant` without a payload
                    self.emit_inst(
                        SsaOp::MakeEnum {
                            enum_name: enum_name.clone(),
                            variant_name: variant_name.clone(),
                            args: Vec::new(),
                        },
                        Some(format!("{}::{}", enum_name, variant_name)),
                        span,
                    )
                } else {
                    let base_val = self.lower_expr(base);
                    self.emit_inst(
                        SsaOp::FieldAccess {
                            base: base_val,
                            field: field.clone(),
                        },
                        Some(field.clone()),
                        span,
                    )
                }
            }
            Expr::Index { base, index, .. } => {
                let base_val = self.lower_expr(base);
                let idx_val = self.lower_expr(index);
                self.emit_inst(
                    SsaOp::Index {
                        base: base_val,
                        index: idx_val,
                    },
                    None,
                    span,
                )
            }
            Expr::ArrayLit(items, _) => {
                let item_vals: Vec<ValueId> = items.iter().map(|i| self.lower_expr(i)).collect();
                self.emit_inst(SsaOp::ArrayLit(item_vals), None, span)
            }
            Expr::TupleLit(items, _) => {
                let item_vals: Vec<ValueId> = items.iter().map(|i| self.lower_expr(i)).collect();
                self.emit_inst(SsaOp::TupleLit(item_vals), None, span)
            }
            Expr::RecordLit(fields, _) => {
                let field_vals: Vec<(String, ValueId)> = fields
                    .iter()
                    .map(|(k, v)| (k.clone(), self.lower_expr(v)))
                    .collect();
                self.emit_inst(SsaOp::RecordLit(field_vals), None, span)
            }
            Expr::Block(block) => self.lower_block(block).unwrap_or_else(|| {
                let val = self.current_func.new_value(None, span);
                self.current_func.const_values.insert(val, LitVal::Unit);
                val
            }),
            Expr::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                let cond_val = self.lower_expr(cond);
                let pre_if_bb = self.current_bb;
                let then_bb = self.new_block("if_then");
                let else_bb = self.new_block("if_else");
                let merge_bb = self.new_block("if_merge");

                self.current_func.block_mut(pre_if_bb).terminator = SsaTerminator::Branch {
                    cond: cond_val,
                    then_bb,
                    else_bb,
                    span,
                };
                self.current_func
                    .block_mut(then_bb)
                    .predecessors
                    .push(pre_if_bb);
                self.current_func
                    .block_mut(else_bb)
                    .predecessors
                    .push(pre_if_bb);

                // Lower then branch
                let outer_envs = self.env_cache.clone();
                self.current_bb = then_bb;
                let then_init_defs = self.var_defs[&pre_if_bb].clone();
                self.var_defs.insert(then_bb, then_init_defs);
                let then_result = self.lower_block(then_branch);
                let then_end_bb = self.current_bb;
                let then_reaches_merge = !self.current_func.block(then_end_bb).is_terminated();
                if then_reaches_merge {
                    self.goto(then_end_bb, merge_bb, span);
                }

                // Lower else branch
                self.env_cache = outer_envs.clone();
                self.current_bb = else_bb;
                let else_init_defs = self.var_defs[&pre_if_bb].clone();
                self.var_defs.insert(else_bb, else_init_defs);
                let else_result = if let Some(eb) = else_branch {
                    self.lower_block(eb)
                } else {
                    None
                };
                let else_end_bb = self.current_bb;
                let else_reaches_merge = !self.current_func.block(else_end_bb).is_terminated();
                if else_reaches_merge {
                    self.goto(else_end_bb, merge_bb, span);
                }

                self.env_cache = outer_envs;

                // In merge_bb, insert phis for modified variables
                let live_ends: Vec<BlockId> = [
                    (then_reaches_merge, then_end_bb),
                    (else_reaches_merge, else_end_bb),
                ]
                .into_iter()
                .filter_map(|(reaches_merge, block)| reaches_merge.then_some(block))
                .collect();
                self.join_vars(pre_if_bb, &live_ends, merge_bb, span);
                self.current_bb = merge_bb;

                if live_ends.is_empty() {
                    self.current_func.block_mut(merge_bb).terminator =
                        SsaTerminator::Unreachable(span);
                    self.current_bb = else_end_bb;
                }

                // If this is an expression with values from both branches, join them
                if then_reaches_merge && else_reaches_merge {
                    if let (Some(vt), Some(ve)) = (then_result, else_result) {
                        let res_val = self
                            .current_func
                            .new_value(Some("if_res".to_string()), span);
                        self.current_func.block_mut(merge_bb).phis.push(Phi {
                            dst: res_val,
                            incoming: vec![(then_end_bb, vt), (else_end_bb, ve)],
                            span,
                        });
                        res_val
                    } else {
                        then_result.or(else_result).unwrap_or_else(|| {
                            let val = self.current_func.new_value(None, span);
                            self.current_func.const_values.insert(val, LitVal::Unit);
                            val
                        })
                    }
                } else if then_reaches_merge {
                    then_result.unwrap_or_else(|| {
                        let val = self.current_func.new_value(None, span);
                        self.current_func.const_values.insert(val, LitVal::Unit);
                        val
                    })
                } else if else_reaches_merge {
                    else_result.unwrap_or_else(|| {
                        let val = self.current_func.new_value(None, span);
                        self.current_func.const_values.insert(val, LitVal::Unit);
                        val
                    })
                } else {
                    let val = self.current_func.new_value(None, span);
                    self.current_func.const_values.insert(val, LitVal::Unit);
                    val
                }
            }
            Expr::Match { arms, selective: true, after, .. } => self.lower_selective_receive(arms, after.as_deref(), span),
            Expr::Match { target, arms, exhaustive, .. } => {
                let target_val = self.lower_expr(target);
                let pre_match_bb = self.current_bb;
                let default_bb = self.new_block("match_default");
                let exit_bb = self.new_block("match_exit");

                let mut ssa_arms = Vec::new();
                let mut arm_results = Vec::new();
                let mut last_end_bb = pre_match_bb;
                let outer_envs = self.env_cache.clone();

                for arm in arms {
                    let arm_bb = self.new_block("match_arm");
                    self.current_func
                        .block_mut(arm_bb)
                        .predecessors
                        .push(pre_match_bb);

                    let arm_defs = self.var_defs[&pre_match_bb].clone();
                    self.var_defs.insert(arm_bb, arm_defs);
                    self.current_bb = arm_bb;
                    self.scopes.push(HashMap::new());
                    let mut bindings = Vec::new();

                    // Collect pattern bindings and create SSA values for them
                    self.collect_pattern_bindings_into_ssa(&arm.pattern, &mut bindings);

                    ssa_arms.push(SsaMatchArm {
                        pattern: arm.pattern.clone(),
                        target_bb: arm_bb,
                        bindings,
                    });

                    // Lower arm body in arm_bb
                    let body_res = self.lower_expr(&arm.body);
                    self.scopes.pop();
                    self.env_cache = outer_envs.clone();
                    let arm_end_bb = self.current_bb;
                    last_end_bb = arm_end_bb;
                    if !self.current_func.block(arm_end_bb).is_terminated() {
                        self.goto(arm_end_bb, exit_bb, span);
                        arm_results.push((arm_end_bb, body_res));
                    }
                }

                // In default_bb: no arm matched, so carry on with every variable unchanged
                self.current_func
                    .block_mut(default_bb)
                    .predecessors
                    .push(pre_match_bb);
                let default_defs = self.var_defs[&pre_match_bb].clone();
                self.var_defs.insert(default_bb, default_defs);
                // An exhaustive match (a `catch`) never gets here, and must not give a value of its own.
                if !*exhaustive {
                    self.goto(default_bb, exit_bb, span);
                }

                // Terminate pre_match_bb with SsaTerminator::Match
                self.current_func.block_mut(pre_match_bb).terminator = SsaTerminator::Match {
                    target: target_val,
                    arms: ssa_arms,
                    default_bb,
                    selective: false,
                    exhaustive: *exhaustive,
                    span,
                };

                // In exit_bb, join the variables the arms assigned
                let exits = self.current_func.block(exit_bb).predecessors.clone();
                self.join_vars(pre_match_bb, &exits, exit_bb, span);
                self.current_bb = exit_bb;
                if *exhaustive && exits.is_empty() {
                    // Every arm returned: nothing comes after the match.
                    self.current_bb = last_end_bb;
                }

                // If arms produced values, join with a Phi
                if !arm_results.is_empty() {
                    let res_val = self
                        .current_func
                        .new_value(Some("match_res".to_string()), span);
                    self.current_func.block_mut(exit_bb).phis.push(Phi {
                        dst: res_val,
                        incoming: arm_results,
                        span,
                    });
                    res_val
                } else {
                    let val = self.current_func.new_value(None, span);
                    self.current_func.const_values.insert(val, LitVal::Unit);
                    val
                }
            }
            Expr::Spawn { callee, args, .. } => {
                let callee_val = self.lower_expr(callee);
                let arg_vals: Vec<ValueId> = args.iter().map(|a| self.lower_expr(a)).collect();
                self.emit_inst(
                    SsaOp::Spawn {
                        callee: callee_val,
                        args: arg_vals,
                    },
                    None,
                    span,
                )
            }
            Expr::Send {
                receiver, message, ..
            } => {
                let recv_val = self.lower_expr(receiver);
                let msg_val = self.lower_expr(message);
                self.emit_inst(
                    SsaOp::Send {
                        receiver: recv_val,
                        message: msg_val,
                    },
                    None,
                    span,
                )
            }
            Expr::Receive(_) => self.emit_inst(SsaOp::Receive, None, span),
            Expr::MacroCall { span, .. } => {
                let val = self.current_func.new_value(None, *span);
                self.current_func.const_values.insert(val, LitVal::Unit);
                val
            }
            Expr::Lambda {
                params,
                ret_type,
                body,
                span,
            } => {
                // Lambda creates a nested function in SsaProgram
                let lambda_name = format!("lambda_{}_{}", span.line, span.col);
                let expected_name = format!("{}.{}", self.compiled_name, lambda_name);

                let compiled_name = self
                    .resolved
                    .functions
                    .iter()
                    .find(|function| function.compiled_name == expected_name)
                    .map(|function| function.compiled_name.clone())
                    .unwrap_or(expected_name);
                let lambda_fn_def = FnDef {
                    attrs: vec![],
                    is_macro: false,
                    name: lambda_name.clone(),
                    type_params: vec![],
                    params: params.clone(),
                    ret_type: ret_type.clone(),
                    body: body.clone(),
                    span: *span,
                };
                let nested_fn = SsaBuilder::build_function_with_compiled_name(
                    self.resolved,
                    &lambda_fn_def,
                    compiled_name.clone(),
                    &mut self.nested_functions,
                );
                self.nested_functions.push(nested_fn);

                let upvals = self
                    .resolved
                    .functions
                    .iter()
                    .find(|f| f.compiled_name == compiled_name)
                    .map(|f| &f.upvalues);
                let mut captured_values = Vec::new();
                if let Some(upvals) = upvals {
                    for u in upvals {
                        if let Some(v) = self.get_var(&u.name) {
                            captured_values.push(v);
                        } else {
                            let v = self.emit_inst(
                                SsaOp::Upvalue(u.parent_index),
                                Some(u.name.clone()),
                                *span,
                            );
                            captured_values.push(v);
                        }
                    }
                }
                if captured_values.is_empty() {
                    self.emit_inst(
                        SsaOp::GlobalRef(compiled_name.clone()),
                        Some(compiled_name),
                        *span,
                    )
                } else {
                    let env_val = if let Some(&cached_env) = self.env_cache.get(&captured_values) {
                        cached_env
                    } else {
                        let ev = self.emit_inst(
                            SsaOp::MakeEnv(captured_values.clone()),
                            Some("env".to_string()),
                            *span,
                        );
                        self.env_cache.insert(captured_values, ev);
                        ev
                    };
                    self.emit_inst(
                        SsaOp::MakeClosure {
                            func: compiled_name.clone(),
                            env: Some(env_val),
                        },
                        Some(compiled_name),
                        *span,
                    )
                }
            }
        }
    }

    fn collect_pattern_bindings_into_ssa(
        &mut self,
        pat: &PatternNode,
        bindings: &mut Vec<(String, ValueId)>,
    ) {
        let span = pat.span();
        match pat {
            PatternNode::Bind(name, _) => {
                let val = self.current_func.new_value(Some(name.clone()), span);
                bindings.push((name.clone(), val));
                self.declare_var(name, val);
            }
            PatternNode::Tuple(pats, _) => {
                for p in pats {
                    self.collect_pattern_bindings_into_ssa(p, bindings);
                }
            }
            PatternNode::Struct { fields, .. } => {
                for field in fields {
                    match field.clone() {
                        StructPatternNode::KeyValue { value, .. } => {
                            self.collect_pattern_bindings_into_ssa(&value, bindings);
                        }
                        StructPatternNode::Shorthand { key, span } => {
                            let val = self.current_func.new_value(Some(key.clone()), span);
                            bindings.push((key.clone(), val));
                            self.declare_var(&key, val);
                        }
                    }
                }
            }
            PatternNode::EnumVariant { args, .. } => {
                for arg in args {
                    self.collect_pattern_bindings_into_ssa(arg, bindings);
                }
            }
            PatternNode::Array { segments, .. } => {
                for seg in segments {
                    match seg {
                        PatternSegment::Element(p) => {
                            self.collect_pattern_bindings_into_ssa(p, bindings);
                        }
                        PatternSegment::BindList(name, seg_span) => {
                            let val = self.current_func.new_value(Some(name.clone()), *seg_span);
                            bindings.push((name.clone(), val));
                            self.declare_var(name, val);
                        }
                        PatternSegment::WildcardList(_) => {}
                    }
                }
            }
            PatternNode::Wildcard(_) | PatternNode::Literal(_, _) | PatternNode::Range { .. } => {}
        }
    }

    /// Variables from the current scopes that running `block` may assign.
    fn collect_assigned_vars_in_block(&self, block: &Block) -> BTreeSet<VarId> {
        let mut set = BTreeSet::new();
        for stmt in &block.stmts {
            match stmt {
                Stmt::Let { init, .. } | Stmt::Const { init, .. } => {
                    self.collect_assigned_vars_in_expr(init, &mut set);
                }
                Stmt::Assign { target, val, .. } | Stmt::AugAssign { target, val, .. } => {
                    if let Expr::Ident(name, _) = target {
                        set.extend(self.lookup_var(name));
                    }
                    self.collect_assigned_vars_in_expr(target, &mut set);
                    self.collect_assigned_vars_in_expr(val, &mut set);
                }
                Stmt::While { cond, body, .. } => {
                    self.collect_assigned_vars_in_expr(cond, &mut set);
                    set.extend(self.collect_assigned_vars_in_block(body));
                }
                Stmt::Loop { body, .. } => {
                    set.extend(self.collect_assigned_vars_in_block(body));
                }
                Stmt::Return { val, .. } => {
                    if let Some(val) = val {
                        self.collect_assigned_vars_in_expr(val, &mut set);
                    }
                }
                Stmt::Break(_) | Stmt::Continue(_) => {}
                Stmt::Expr(expr) => self.collect_assigned_vars_in_expr(expr, &mut set),
            }
        }
        if let Some(ref tail) = block.tail_expr {
            self.collect_assigned_vars_in_expr(tail, &mut set);
        }
        set
    }

    fn collect_assigned_vars_in_expr(&self, expr: &Expr, set: &mut BTreeSet<VarId>) {
        match expr {
            Expr::Literal(..) | Expr::Ident(..) | Expr::Atom(..) | Expr::Receive(_) => {}
            Expr::MacroCall { args, .. } => {
                for a in args {
                    self.collect_assigned_vars_in_expr(a, set);
                }
            }
            // A lambda body runs later and assigns through its own environment
            Expr::Lambda { .. } => {}
            Expr::InterpolatedString(parts, _) => {
                for part in parts {
                    if let StringPart::Expr(e) = part {
                        self.collect_assigned_vars_in_expr(e, set);
                    }
                }
            }
            Expr::Binary { left, right, .. } => {
                self.collect_assigned_vars_in_expr(left, set);
                self.collect_assigned_vars_in_expr(right, set);
            }
            Expr::Unary { operand, .. } => self.collect_assigned_vars_in_expr(operand, set),
            Expr::Call { callee, args, .. } | Expr::Spawn { callee, args, .. } => {
                self.collect_assigned_vars_in_expr(callee, set);
                for arg in args {
                    self.collect_assigned_vars_in_expr(arg, set);
                }
            }
            Expr::FieldAccess { base, .. } => self.collect_assigned_vars_in_expr(base, set),
            Expr::Index { base, index, .. } => {
                self.collect_assigned_vars_in_expr(base, set);
                self.collect_assigned_vars_in_expr(index, set);
            }
            Expr::ArrayLit(items, _) | Expr::TupleLit(items, _) => {
                for item in items {
                    self.collect_assigned_vars_in_expr(item, set);
                }
            }
            Expr::RecordLit(fields, _) => {
                for (_, item) in fields {
                    self.collect_assigned_vars_in_expr(item, set);
                }
            }
            Expr::Block(b) => set.extend(self.collect_assigned_vars_in_block(b)),
            Expr::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                self.collect_assigned_vars_in_expr(cond, set);
                set.extend(self.collect_assigned_vars_in_block(then_branch));
                if let Some(eb) = else_branch {
                    set.extend(self.collect_assigned_vars_in_block(eb));
                }
            }
            Expr::Match { target, arms, after, .. } => {
                self.collect_assigned_vars_in_expr(target, set);
                for arm in arms {
                    self.collect_assigned_vars_in_expr(&arm.body, set);
                }
                if let Some(after) = after {
                    self.collect_assigned_vars_in_expr(&after.0, set);
                    self.collect_assigned_vars_in_expr(&after.1, set);
                }
            }
            Expr::Send {
                receiver, message, ..
            } => {
                self.collect_assigned_vars_in_expr(receiver, set);
                self.collect_assigned_vars_in_expr(message, set);
            }
        }
    }
}

pub fn build_ssa_program(resolved: &ResolvedProgram, module: &Module) -> SsaProgram {
    let mut functions = Vec::new();

    for item in &module.items {
        match item {
            Item::Decl(Decl::Fn(f)) => {
                let mut nested = Vec::new();
                let compiled_name = find_compiled_function_name(resolved, &module.path, f, None);
                let ssa_fn = SsaBuilder::build_function_with_compiled_name(
                    resolved,
                    f,
                    compiled_name,
                    &mut nested,
                );
                functions.extend(nested);
                functions.push(ssa_fn);
            }
            Item::Decl(Decl::Impl(impl_def)) => {
                for method in &impl_def.methods {
                    let mut nested = Vec::new();
                    let compiled_name =
                        find_compiled_function_name(resolved, &module.path, method, Some(impl_def));
                    let ssa_fn = SsaBuilder::build_function_with_compiled_name(
                        resolved,
                        method,
                        compiled_name,
                        &mut nested,
                    );
                    functions.extend(nested);
                    functions.push(ssa_fn);
                }
            }
            _ => {}
        }
    }

    for imp in &resolved.imported_modules {
        for item in &imp.items {
            match item {
                Item::Decl(Decl::Fn(f)) => {
                    if f.name != "main" {
                        let mut nested = Vec::new();
                        let compiled_name =
                            find_compiled_function_name(resolved, &imp.path, f, None);
                        let ssa_fn = SsaBuilder::build_function_with_compiled_name(
                            resolved,
                            f,
                            compiled_name,
                            &mut nested,
                        );
                        functions.extend(nested);
                        functions.push(ssa_fn);
                    }
                }
                Item::Decl(Decl::Impl(impl_def)) => {
                    for method in &impl_def.methods {
                        let mut nested = Vec::new();
                        let compiled_name = find_compiled_function_name(
                            resolved,
                            &imp.path,
                            method,
                            Some(impl_def),
                        );
                        let ssa_fn = SsaBuilder::build_function_with_compiled_name(
                            resolved,
                            method,
                            compiled_name,
                            &mut nested,
                        );
                        functions.extend(nested);
                        functions.push(ssa_fn);
                    }
                }
                _ => {}
            }
        }
    }

    let top_level_stmts: Vec<Stmt> = module
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Stmt(s) => Some(s.clone()),
            _ => None,
        })
        .collect();

    let has_main = module.items.iter().any(|item| match item {
        Item::Decl(Decl::Fn(f)) => f.name == "main",
        _ => false,
    });

    if !has_main && !top_level_stmts.is_empty() {
        let span = top_level_stmts[0].span();
        let main_fn_def = FnDef {
            attrs: vec![],
            is_macro: false,
            name: "main".to_string(),
            type_params: vec![],
            params: vec![],
            ret_type: None,
            body: Block {
                stmts: top_level_stmts,
                tail_expr: None,
                span,
            },
            span,
        };
        let mut nested = Vec::new();
        let ssa_fn = SsaBuilder::build_function_with_nested(resolved, &main_fn_def, &mut nested);
        functions.extend(nested);
        functions.push(ssa_fn);
    }

    SsaProgram {
        functions,
        structs: resolved.structs.clone(),
        enums: resolved.enums.clone(),
    }
}

fn find_compiled_function_name(
    resolved: &ResolvedProgram,
    module_path: &std::path::Path,
    function: &FnDef,
    impl_def: Option<&ImplDef>,
) -> String {
    let module_path = module_path.to_string_lossy();

    let parent = if let Some(impl_def) = impl_def {
        match &impl_def.for_protocol {
            Some(proto_name)
                if proto_name.get_compiled_name() == "ToString"
                    && matches!(
                        impl_def.target_type.get_compiled_name().as_str(),
                        "Int" | "Float" | "Bool" | "String"
                    ) =>
            {
                format!(
                    "__ionvm.prelude.{}.#ToString",
                    impl_def.target_type.get_compiled_name()
                )
            }
            Some(proto_name) => format!(
                "{}.{}.#{}",
                module_path,
                impl_def.target_type.get_compiled_name(),
                proto_name.get_compiled_name()
            ),
            None => format!(
                "{}.{}",
                module_path,
                impl_def.target_type.get_compiled_name()
            ),
        }
    } else {
        module_path.to_string()
    };

    let expected_name = if function.name == "main" && impl_def.is_none() {
        "main".to_string()
    } else {
        format!("{}.{}", parent, function.name)
    };

    resolved
        .functions
        .iter()
        .find(|resolved_function| resolved_function.compiled_name == expected_name)
        .map(|resolved_function| resolved_function.compiled_name.clone())
        .unwrap_or(expected_name)
}

pub fn eval_unary_const(op: UnaryOp, lit: &LitVal) -> Option<LitVal> {
    match (op, lit) {
        (UnaryOp::Not, LitVal::Bool(b)) => Some(LitVal::Bool(!b)),
        (UnaryOp::Neg, LitVal::Int(i)) => Some(LitVal::Int(-i)),
        (UnaryOp::Neg, LitVal::Float(f)) => Some(LitVal::Float(-f)),
        _ => None,
    }
}

pub fn eval_binary_const(op: BinOp, left: &LitVal, right: &LitVal) -> Option<LitVal> {
    match (op, left, right) {
        // Int arithmetic
        (BinOp::Add, LitVal::Int(l), LitVal::Int(r)) => Some(LitVal::Int(l.wrapping_add(*r))),
        (BinOp::Sub, LitVal::Int(l), LitVal::Int(r)) => Some(LitVal::Int(l.wrapping_sub(*r))),
        (BinOp::Mul, LitVal::Int(l), LitVal::Int(r)) => Some(LitVal::Int(l.wrapping_mul(*r))),
        (BinOp::Div, LitVal::Int(l), LitVal::Int(r)) if *r != 0 => Some(LitVal::Int(l / r)),
        (BinOp::Rem, LitVal::Int(l), LitVal::Int(r)) if *r != 0 => Some(LitVal::Int(l % r)),

        // Float arithmetic
        (BinOp::Add, LitVal::Float(l), LitVal::Float(r)) => Some(LitVal::Float(l + r)),
        (BinOp::Sub, LitVal::Float(l), LitVal::Float(r)) => Some(LitVal::Float(l - r)),
        (BinOp::Mul, LitVal::Float(l), LitVal::Float(r)) => Some(LitVal::Float(l * r)),
        (BinOp::Div, LitVal::Float(l), LitVal::Float(r)) => Some(LitVal::Float(l / r)),

        // Comparisons
        (BinOp::Eq, LitVal::Int(l), LitVal::Int(r)) => Some(LitVal::Bool(l == r)),
        (BinOp::NotEq, LitVal::Int(l), LitVal::Int(r)) => Some(LitVal::Bool(l != r)),
        (BinOp::Lt, LitVal::Int(l), LitVal::Int(r)) => Some(LitVal::Bool(l < r)),
        (BinOp::LtEq, LitVal::Int(l), LitVal::Int(r)) => Some(LitVal::Bool(l <= r)),
        (BinOp::Gt, LitVal::Int(l), LitVal::Int(r)) => Some(LitVal::Bool(l > r)),
        (BinOp::GtEq, LitVal::Int(l), LitVal::Int(r)) => Some(LitVal::Bool(l >= r)),

        (BinOp::Eq, LitVal::Float(l), LitVal::Float(r)) => Some(LitVal::Bool(l == r)),
        (BinOp::NotEq, LitVal::Float(l), LitVal::Float(r)) => Some(LitVal::Bool(l != r)),
        (BinOp::Lt, LitVal::Float(l), LitVal::Float(r)) => Some(LitVal::Bool(l < r)),
        (BinOp::LtEq, LitVal::Float(l), LitVal::Float(r)) => Some(LitVal::Bool(l <= r)),
        (BinOp::Gt, LitVal::Float(l), LitVal::Float(r)) => Some(LitVal::Bool(l > r)),
        (BinOp::GtEq, LitVal::Float(l), LitVal::Float(r)) => Some(LitVal::Bool(l >= r)),

        (BinOp::Eq, LitVal::Bool(l), LitVal::Bool(r)) => Some(LitVal::Bool(l == r)),
        (BinOp::NotEq, LitVal::Bool(l), LitVal::Bool(r)) => Some(LitVal::Bool(l != r)),
        (BinOp::And, LitVal::Bool(l), LitVal::Bool(r)) => Some(LitVal::Bool(*l && *r)),
        (BinOp::Or, LitVal::Bool(l), LitVal::Bool(r)) => Some(LitVal::Bool(*l || *r)),

        (BinOp::Eq, LitVal::String(l), LitVal::String(r)) => Some(LitVal::Bool(l == r)),
        (BinOp::NotEq, LitVal::String(l), LitVal::String(r)) => Some(LitVal::Bool(l != r)),

        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sema::resolve;
    use crate::syntax::parse;

    #[test]
    fn test_ssa_builder_simple_function() {
        let src = r#"
        fn add(a: Int, b: Int) -> Int: {
            return a + b;
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        assert_eq!(ssa.functions.len(), 1);
        let f = &ssa.functions[0];
        assert_eq!(f.name, resolved.functions[0].compiled_name);
        assert_eq!(f.params.len(), 2);
        // Display LLVM-like IR
        let ir = format!("{}", f);
        assert!(ir.contains("add"));
        assert!(ir.contains("ret"));
    }

    #[test]
    fn test_ssa_builder_if_phi() {
        let src = r#"
        fn max(a: Int, b: Int) -> Int: {
            let res = 0;
            if a > b: {
                res = a;
            } else: {
                res = b;
            }
            return res;
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let f = &ssa.functions[0];
        let ir = format!("{}", f);
        // Verify phi node was generated at if_merge
        assert!(ir.contains("phi ["));
        assert!(ir.contains("ret"));
    }

    #[test]
    fn test_ssa_builder_while_loop_phi() {
        let src = r#"
        fn count_to(limit: Int) -> Int: {
            let i = 0;
            let sum = 0;
            while i < limit: {
                sum = sum + i;
                i = i + 1;
            }
            return sum;
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let f = &ssa.functions[0];
        let ir = format!("{}", f);
        // Header must have phi nodes for i and sum
        assert!(ir.contains("while_hdr"));
        assert!(ir.contains("phi ["));
    }

    #[test]
    fn test_ssa_builder_match_array_decomposition() {
        let src = r#"
        fn head_tail_sum(arr: Array[Int]) -> Int: {
            match arr: {
                [..a | b] => b,
                [head | ..tail] => head,
                _ => 0,
            }
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let f = &ssa.functions[0];
        let ir = format!("{}", f);
        assert!(ir.contains("match"));
        assert!(ir.contains("match_arm"));
        assert!(ir.contains("phi ["));
    }
}
