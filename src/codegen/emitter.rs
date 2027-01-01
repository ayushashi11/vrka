use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use vmm::bytecode::instruction::{Bytecode, Instruction, OperandType};
use vmm::bytecode::opcode::Opcode;
use vmm::bytecode::types::{Layout, LayoutKind, Ty};
use vmm::lang::matcher::{ArrayPattern, ListSegment, Pattern};
use vmm::lang::types::{Function, FunctionType, Object, Protection, Value};

use crate::codegen::regalloc::RegAlloc;
use crate::codegen::typing::{self, Hints};
use crate::mir::ssa::{
    BlockId, SsaFunction, SsaInst, SsaOp, SsaProgram, SsaTerminator, StringPartValue, ValueId,
};
use crate::syntax::StructPatternNode;
use crate::syntax::cst::{BinOp, LitVal, PatternNode, TypeAnn, UnaryOp};
use crate::types::ty::Type;

fn lit_to_value(lit: &LitVal) -> Value {
    match lit {
        LitVal::Int(i) => Value::Int(*i),
        LitVal::Float(f) => Value::Float(*f),
        LitVal::Bool(b) => Value::Bool(*b),
        LitVal::String(s) => Value::String(s.clone()),
        LitVal::Nil | LitVal::Unit => Value::Nil,
    }
}

pub fn resolve_qualified_name(path: &[String]) -> String {
    match (
        path.get(0).map(|s| s.as_str()),
        path.get(1).map(|s| s.as_str()),
    ) {
        (Some("str") | Some("String"), Some(m)) => match m {
            "len" => "str_len".to_string(),
            other => format!("str_{}", other),
        },
        (Some("json"), Some(m)) => format!("json_{}", m),
        (Some("io"), Some(m)) => m.to_string(),
        (Some("std"), Some("io")) if path.len() == 3 => path[2].clone(),
        (Some("std"), Some("net")) if path.len() == 3 => path[2].clone(),
        _ => path.join("."),
    }
}

pub struct CodeEmitter {
    pub functions: Vec<Function>,
    struct_fields: HashMap<String, Vec<String>>,
    enum_variants: HashMap<String, String>,
    type_prototypes: HashMap<String, String>,
    /// Structs and enums by the names an annotation can use for them.
    type_ids: HashMap<String, u32>,
    hints: HashMap<String, Hints>,
}

impl CodeEmitter {
    pub fn new() -> Self {
        Self {
            functions: Vec::new(),
            struct_fields: HashMap::new(),
            enum_variants: HashMap::new(),
            type_prototypes: HashMap::new(),
            type_ids: HashMap::new(),
            hints: HashMap::new(),
        }
    }

    pub fn emit_program(program: &SsaProgram) -> Bytecode {
        Self::emit_program_with_types(program, None)
    }

    pub fn emit_program_with_types(
        program: &SsaProgram,
        type_maps: Option<&HashMap<String, HashMap<ValueId, Type>>>,
    ) -> Bytecode {
        let mut emitter = CodeEmitter::new();
        emitter.struct_fields = program
            .structs
            .iter()
            .map(|struct_def| {
                (
                    struct_def.name.clone(),
                    struct_def
                        .fields
                        .iter()
                        .map(|field| field.name.clone())
                        .collect(),
                )
            })
            .collect();
        // A pattern checks the enum of its variant only when one enum has the variant; where
        // several enums share a variant name the arm matches on the variant alone.
        let mut variant_enums: HashMap<String, Option<String>> = HashMap::new();
        for enum_def in &program.enums {
            for variant in &enum_def.variants {
                variant_enums
                    .entry(variant.name.clone())
                    .and_modify(|known| {
                        if known.as_deref() != Some(enum_def.compiled_name.as_str()) {
                            *known = None;
                        }
                    })
                    .or_insert_with(|| Some(enum_def.compiled_name.clone()));
            }
        }
        emitter.enum_variants = variant_enums
            .into_iter()
            .filter_map(|(variant, enum_name)| Some((variant, enum_name?)))
            .collect();
        for struct_def in &program.structs {
            emitter
                .type_prototypes
                .insert(struct_def.name.clone(), struct_def.compiled_name.clone());
            emitter.type_prototypes.insert(
                struct_def.compiled_name.clone(),
                struct_def.compiled_name.clone(),
            );
        }
        for enum_def in &program.enums {
            emitter
                .type_prototypes
                .insert(enum_def.name.clone(), enum_def.compiled_name.clone());
            emitter.type_prototypes.insert(
                enum_def.compiled_name.clone(),
                enum_def.compiled_name.clone(),
            );
        }
        let layouts = emitter.make_layouts(program);
        for func in &program.functions {
            let fn_types = type_maps.and_then(|m| m.get(&func.name));
            let compiled = emitter.emit_function_with_types(func, fn_types);
            emitter.functions.push(compiled);
        }

        // Register all built-in VM functions as Native functions
        for b in crate::builtins::Builtins::all() {
            // A program's own function wins over a built-in one with the same name.
            if emitter.functions.iter().any(|f| f.name == b.name) {
                continue;
            }
            emitter.functions.push(Function::new(
                b.name.to_string(),
                vec![],
                0,
                b.param_types.len(),
                FunctionType::Native,
            ));
        }

        let function_by_name: HashMap<String, usize> = emitter
            .functions
            .iter()
            .map(|function| (function.name.clone(), function.argument_count))
            .collect();
        let object_inits = program
            .structs
            .iter()
            .map(|struct_def| {
                let mut object = Object::new(None);
                object.set_property(
                    "@",
                    Value::String(struct_def.compiled_name.clone()),
                    Protection::Readonly,
                );
                for field in &struct_def.fields {
                    object.set_property(&field.name, Value::Nil, Protection::Writeable);
                }
                for (method_name, compiled_name) in &struct_def.methods {
                    if let Some(argument_count) = function_by_name.get(compiled_name) {
                        let method_ref = Function::new(
                            compiled_name.clone(),
                            Vec::new(),
                            0,
                            *argument_count,
                            FunctionType::Regular,
                        );
                        object.set_property(
                            method_name,
                            Value::Function(Arc::new(RwLock::new(method_ref))),
                            Protection::Writeable,
                        );
                    }
                }
                (
                    struct_def.compiled_name.clone(),
                    Arc::new(RwLock::new(object)),
                )
            })
            .chain(program.enums.iter().map(|enum_def| {
                let mut object = Object::new(None);
                object.set_property(
                    "@",
                    Value::String(enum_def.compiled_name.clone()),
                    Protection::Readonly,
                );
                for function in &program.functions {
                    let Some(suffix) = function.name.strip_prefix(&enum_def.compiled_name) else {
                        continue;
                    };
                    let suffix = if suffix.starts_with('<') {
                        let Some(generic_end) = suffix.find('>') else {
                            continue;
                        };
                        &suffix[generic_end + 1..]
                    } else {
                        suffix
                    };
                    let Some(method_path) = suffix.strip_prefix('.') else {
                        continue;
                    };
                    let Some(method_name) = method_path.rsplit('.').next() else {
                        continue;
                    };
                    if method_name.is_empty() {
                        continue;
                    }
                    if let Some(argument_count) = function_by_name.get(&function.name) {
                        let method_ref = Function::new(
                            function.name.clone(),
                            Vec::new(),
                            0,
                            *argument_count,
                            FunctionType::Regular,
                        );
                        object.set_property(
                            method_name,
                            Value::Function(Arc::new(RwLock::new(method_ref))),
                            Protection::Writeable,
                        );
                    }
                }
                (
                    enum_def.compiled_name.clone(),
                    Arc::new(RwLock::new(object)),
                )
            }))
            .collect();

        let mut bytecode = Bytecode {
            functions: emitter.functions,
            entry_point: "main".to_string(),
            native_declarations: vec![],
            object_inits,
            layouts: None,
        };
        typing::add_types(&mut bytecode, layouts, &emitter.hints);
        bytecode
    }

    /// The structs and enums of the program, with the types they were annotated with.
    fn make_layouts(&mut self, program: &SsaProgram) -> Vec<Layout> {
        let names = program
            .structs
            .iter()
            .map(|s| (&s.name, &s.compiled_name))
            .chain(program.enums.iter().map(|e| (&e.name, &e.compiled_name)));
        let mut shared = Vec::new();
        for (id, (name, compiled_name)) in names.enumerate() {
            self.type_ids.insert(compiled_name.clone(), id as u32);
            if name != compiled_name && self.type_ids.insert(name.clone(), id as u32).is_some() {
                shared.push(name.clone());
            }
        }
        // Two modules can each have a type of this name, and an annotation doesn't say which.
        for name in shared {
            self.type_ids.remove(&name);
        }

        let structs = program.structs.iter().map(|s| {
            let fields = s.fields.iter().map(|f| (f.name.clone(), self.annotated(&f.type_ann)));
            (&s.compiled_name, LayoutKind::Struct(fields.collect()))
        });
        let enums = program.enums.iter().map(|e| {
            let variants = e.variants.iter().map(|v| {
                (v.name.clone(), v.payload.iter().map(|ty| self.annotated(ty)).collect())
            });
            (&e.compiled_name, LayoutKind::Enum(variants.collect()))
        });
        structs
            .chain(enums)
            .enumerate()
            .map(|(id, (name, kind))| Layout { id: id as u32, name: name.clone(), kind })
            .collect()
    }

    /// The type for an annotation. `Any` for one the bytecode has no type for: a type parameter, a
    /// protocol, a record or a function.
    fn annotated(&self, ann: &TypeAnn) -> Ty {
        let TypeAnn::Named { name, args, .. } = ann else {
            return if matches!(ann, TypeAnn::Tuple(..)) { Ty::Array } else { Ty::Any };
        };
        let item = args.first().map(|arg| self.annotated(arg));
        match (name.as_str(), item) {
            ("Int", _) => Ty::Int,
            ("Float", _) => Ty::Float,
            ("Bool", _) => Ty::Bool,
            ("String", _) => Ty::Text,
            ("IntArray", _) | ("Array" | "List", Some(Ty::Int)) => Ty::IntArray,
            ("FloatArray", _) | ("Array" | "List", Some(Ty::Float)) => Ty::FloatArray,
            ("Array" | "List", Some(_)) => Ty::Array,
            ("shared", Some(Ty::Int)) => Ty::SharedInts,
            ("shared", Some(Ty::Float)) => Ty::SharedFloats,
            ("shared", Some(Ty::Bool)) => Ty::SharedBools,
            (crate::types::ty::SHARED_STRUCT, Some(Ty::Named(id))) => Ty::SharedStruct(id),
            _ => self.type_ids.get(name).map_or(Ty::Any, |id| Ty::Named(*id)),
        }
    }

    /// The type to try for a value that wasn't annotated.
    fn inferred(ty: &Type) -> Option<Ty> {
        match ty {
            Type::Int => Some(Ty::Int),
            Type::Float => Some(Ty::Float),
            Type::Bool => Some(Ty::Bool),
            Type::String => Some(Ty::Text),
            Type::IntArray => Some(Ty::IntArray),
            Type::FloatArray => Some(Ty::FloatArray),
            Type::Array(item) if **item == Type::Int => Some(Ty::IntArray),
            Type::Array(item) if **item == Type::Float => Some(Ty::FloatArray),
            Type::Shared(item) if **item == Type::Int => Some(Ty::SharedInts),
            Type::Shared(item) if **item == Type::Float => Some(Ty::SharedFloats),
            Type::Shared(item) if **item == Type::Bool => Some(Ty::SharedBools),
            _ => None,
        }
    }

    fn make_hints(
        &self,
        func: &SsaFunction,
        regalloc: &RegAlloc,
        types: Option<&HashMap<ValueId, Type>>,
    ) -> Hints {
        let inferred = |value: &ValueId| types.and_then(|t| t.get(value)).and_then(Self::inferred);
        let known = |ann: &TypeAnn| Some(self.annotated(ann)).filter(|ty| *ty != Ty::Any);
        Hints {
            params: func
                .params
                .iter()
                .map(|(_, value, ann)| match ann {
                    Some(ann) => known(ann),
                    None => inferred(value),
                })
                .collect(),
            ret: func.ret_type.as_ref().and_then(known),
            registers: regalloc
                .map
                .iter()
                .filter_map(|(value, register)| Some((*register, inferred(value)?)))
                .collect(),
        }
    }

    pub fn emit_function(&mut self, func: &SsaFunction) -> Function {
        self.emit_function_with_types(func, None)
    }

    pub fn emit_function_with_types(
        &mut self,
        func: &SsaFunction,
        types: Option<&HashMap<ValueId, Type>>,
    ) -> Function {
        let mut instructions: Vec<Instruction> = Vec::new();
        let mut block_offsets: HashMap<BlockId, usize> = HashMap::new();
        let mut jump_fixups: Vec<(usize, usize, BlockId)> = Vec::new(); // (inst_idx, operand_idx, target_bb)

        // Pre-scan all constants and global function references in the function
        let mut const_values: HashMap<ValueId, LitVal> = func.const_values.clone();
        let mut global_fn_names: HashMap<ValueId, String> = HashMap::new();
        let mut value_ops: HashMap<ValueId, SsaOp> = HashMap::new();
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Some(dst) = inst.dst {
                    value_ops.insert(dst, inst.op.clone());
                }
                match &inst.op {
                    SsaOp::Const(lit) => {
                        if let Some(val_id) = inst.dst {
                            const_values.insert(val_id, lit.clone());
                        }
                    }
                    SsaOp::GlobalRef(name) => {
                        if let Some(val_id) = inst.dst {
                            global_fn_names.insert(val_id, name.clone());
                        }
                    }
                    SsaOp::QualifiedGlobal(path) => {
                        if let Some(val_id) = inst.dst {
                            global_fn_names.insert(val_id, resolve_qualified_name(path));
                        }
                    }
                    _ => {}
                }
            }
        }

        // Iterative CCR constant folding pass beforehand during compilation
        let mut changed = true;
        while changed {
            changed = false;
            for block in &func.blocks {
                for inst in &block.instructions {
                    if let Some(dst) = inst.dst {
                        if const_values.contains_key(&dst) {
                            continue;
                        }
                        match &inst.op {
                            SsaOp::Unary(op, val) => {
                                if let Some(lit) = const_values.get(val).cloned() {
                                    if let Some(folded) =
                                        crate::mir::builder::eval_unary_const(*op, &lit)
                                    {
                                        const_values.insert(dst, folded);
                                        changed = true;
                                    }
                                }
                            }
                            SsaOp::Binary(op, left, right) => {
                                if let (Some(l_lit), Some(r_lit)) = (
                                    const_values.get(left).cloned(),
                                    const_values.get(right).cloned(),
                                ) {
                                    if let Some(folded) =
                                        crate::mir::builder::eval_binary_const(*op, &l_lit, &r_lit)
                                    {
                                        const_values.insert(dst, folded);
                                        changed = true;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        // Compute needed registers: do NOT allocate registers for constants!
        let mut needed = std::collections::HashSet::new();
        for block in &func.blocks {
            for phi in &block.phis {
                needed.insert(phi.dst);
            }
            for inst in &block.instructions {
                if let Some(dst) = inst.dst {
                    if !const_values.contains_key(&dst) {
                        needed.insert(dst);
                    }
                }
            }
            if let SsaTerminator::Match { arms, .. } = &block.terminator {
                for arm in arms {
                    for (_, binding) in &arm.bindings {
                        needed.insert(*binding);
                    }
                }
            }
        }
        let regalloc = RegAlloc::allocate_with_needed(func, &needed);

        let hints = self.make_hints(func, &regalloc, types);
        self.hints.insert(func.name.clone(), hints);

        // Count additional scratch registers needed for env / temp ops
        let mut max_reg = regalloc.total_registers;

        // Ensure entry block is emitted first
        let mut ordered_blocks: Vec<&crate::mir::ssa::BasicBlock> = Vec::new();
        if let Some(entry) = func.blocks.iter().find(|b| b.id == func.entry_block) {
            ordered_blocks.push(entry);
        }
        for block in &func.blocks {
            if block.id != func.entry_block {
                ordered_blocks.push(block);
            }
        }

        // Pass 1: Emit instructions and record block offsets & jump fixups
        for (b_idx, block) in ordered_blocks.iter().enumerate() {
            let bb_start = instructions.len();
            block_offsets.insert(block.id, bb_start);

            // In entry block, copy arguments into parameter registers
            if b_idx == 0 {
                for (arg_idx, (_, val_id, _)) in func.params.iter().enumerate() {
                    let reg = regalloc.get(*val_id);
                    instructions.push(Instruction::new(
                        Opcode::LoadConst,
                        vec![OperandType::Argument(arg_idx), OperandType::Register(reg)],
                    ));
                }
            }

            // Emit instructions in block
            for inst in &block.instructions {
                self.emit_instruction(
                    inst,
                    &regalloc,
                    &const_values,
                    &global_fn_names,
                    &value_ops,
                    types,
                    &mut instructions,
                    &mut max_reg,
                );
            }

            // Emit terminator
            match &block.terminator {
                SsaTerminator::Return(val_opt, _) => {
                    if let Some(val) = val_opt {
                        if let Some(lit) = const_values.get(val) {
                            instructions.push(Instruction::new(
                                Opcode::Ret,
                                vec![OperandType::Constant(lit_to_value(lit))],
                            ));
                        } else {
                            let reg = regalloc.get(*val);
                            instructions.push(Instruction::new(
                                Opcode::Ret,
                                vec![OperandType::Register(reg)],
                            ));
                        }
                    } else {
                        instructions.push(Instruction::new(
                            Opcode::Ret,
                            vec![OperandType::Constant(Value::Nil)],
                        ));
                    }
                }
                SsaTerminator::Goto(target, _) => {
                    // Check if target has phis coming from this block
                    self.emit_phi_moves(
                        func,
                        block.id,
                        *target,
                        &regalloc,
                        &const_values,
                        &mut instructions,
                        &mut max_reg,
                    );
                    let jump_idx = instructions.len();
                    instructions.push(Instruction::new(Opcode::Jump, vec![OperandType::Offset(0)]));
                    jump_fixups.push((jump_idx, 0, *target));
                }
                SsaTerminator::Branch {
                    cond,
                    then_bb,
                    else_bb,
                    ..
                } => {
                    let cond_op = if let Some(lit) = const_values.get(cond) {
                        OperandType::Constant(lit_to_value(lit))
                    } else {
                        OperandType::Register(regalloc.get(*cond))
                    };
                    if b_idx + 1 < ordered_blocks.len() && ordered_blocks[b_idx + 1].id == *then_bb
                    {
                        // Inverted branch: JumpFalse to else_bb, fall-through to then_bb!
                        let else_jump_idx = instructions.len();
                        instructions.push(Instruction::new(
                            Opcode::JumpFalse,
                            vec![cond_op, OperandType::Offset(0)],
                        ));
                        jump_fixups.push((else_jump_idx, 1, *else_bb));
                    } else {
                        let then_jump_idx = instructions.len();
                        instructions.push(Instruction::new(
                            Opcode::JumpTrue,
                            vec![cond_op, OperandType::Offset(0)],
                        ));
                        jump_fixups.push((then_jump_idx, 1, *then_bb));

                        // Else fall-through or jump
                        self.emit_phi_moves(
                            func,
                            block.id,
                            *else_bb,
                            &regalloc,
                            &const_values,
                            &mut instructions,
                            &mut max_reg,
                        );
                        let else_jump_idx = instructions.len();
                        instructions
                            .push(Instruction::new(Opcode::Jump, vec![OperandType::Offset(0)]));
                        jump_fixups.push((else_jump_idx, 0, *else_bb));
                    }
                }
                SsaTerminator::Match {
                    target,
                    arms,
                    default_bb,
                    ..
                } => {
                    let target_op = if let Some(lit) = const_values.get(target) {
                        OperandType::Constant(lit_to_value(lit))
                    } else {
                        OperandType::Register(regalloc.get(*target))
                    };
                    let match_idx = instructions.len();

                    let mut operands = Vec::new();
                    operands.push(target_op);
                    operands.push(OperandType::Offset(arms.len() as i64));

                    for arm in arms {
                        let binding_regs = arm
                            .bindings
                            .iter()
                            .map(|(name, value)| (name.clone(), regalloc.get(*value)))
                            .collect();
                        let pat = self.lower_pattern(&arm.pattern, &regalloc, &binding_regs);
                        operands.push(OperandType::Pattern(pat));
                        operands.push(OperandType::Offset(0)); // placeholder
                    }
                    operands.push(OperandType::Offset(0)); // default placeholder

                    instructions.push(Instruction::new(Opcode::Match, operands));

                    for (arm_idx, arm) in arms.iter().enumerate() {
                        let op_idx = 2 + arm_idx * 2 + 1;
                        jump_fixups.push((match_idx, op_idx, arm.target_bb));
                    }
                    let def_op_idx = 2 + arms.len() * 2;
                    jump_fixups.push((match_idx, def_op_idx, *default_bb));
                }
                SsaTerminator::Unreachable(_) => {
                    let message = Value::String("reached code that can't run".to_string());
                    instructions
                        .push(Instruction::new(Opcode::Trap, vec![OperandType::Constant(message)]));
                }
            }
        }

        // Pass 2: Resolve relative jump offsets
        for (inst_idx, operand_idx, target_bb) in jump_fixups {
            if let Some(&target_pc) = block_offsets.get(&target_bb) {
                let rel_offset = target_pc as i64 - inst_idx as i64;
                instructions[inst_idx].operands[operand_idx] = OperandType::Offset(rel_offset);
            }
        }

        // Detect if function uses closure upvalues
        let is_closure = instructions.iter().any(|i| {
            i.operands
                .iter()
                .any(|op| matches!(op, OperandType::Captured(_)))
        });

        Function {
            name: func.name.clone(),
            instructions,
            register_count: max_reg.max(func.params.len()).max(4),
            argument_count: func.params.len(),
            return_type: None,
            bound_this: None,
            fn_type: if is_closure {
                FunctionType::Closure
            } else {
                FunctionType::Regular
            },
            call_counter: 0,
            jit_compiled_fn: None,
            closure_env: None,
            types: None,
        }
    }

    fn emit_phi_moves(
        &self,
        func: &SsaFunction,
        from_bb: BlockId,
        to_bb: BlockId,
        regalloc: &RegAlloc,
        const_values: &HashMap<ValueId, LitVal>,
        instructions: &mut Vec<Instruction>,
        max_reg: &mut usize,
    ) {
        if let Some(target) = func.blocks.iter().find(|b| b.id == to_bb) {
            let mut pending_moves = Vec::new();
            let mut const_moves = Vec::new();
            for phi in &target.phis {
                for &(incoming_bb, val) in &phi.incoming {
                    if incoming_bb == from_bb {
                        let dst_reg = regalloc.get(phi.dst);
                        if let Some(lit) = const_values.get(&val) {
                            const_moves.push((lit_to_value(lit), dst_reg));
                        } else {
                            let src_reg = regalloc.get(val);
                            if src_reg != dst_reg {
                                pending_moves.push((src_reg, dst_reg));
                            }
                        }
                    }
                }
            }

            // Check if the last instruction is an arithmetic op producing a phi source
            let can_fuse = instructions.last().and_then(|inst| {
                if matches!(
                    inst.opcode,
                    Opcode::Add
                        | Opcode::Sub
                        | Opcode::Mul
                        | Opcode::Div
                        | Opcode::IAddRRR
                        | Opcode::IAddRCR
                        | Opcode::ISubRRR
                        | Opcode::ISubRCR
                        | Opcode::ISubCRR
                        | Opcode::IMulRRR
                        | Opcode::IMulRCR
                        | Opcode::IDivRCR
                        | Opcode::IDivCRR
                        | Opcode::IRemRCR
                        | Opcode::IRemCRR
                ) {
                    inst.operands.get(2).and_then(|op| match op {
                        OperandType::Register(r) => Some(*r),
                        _ => None,
                    })
                } else {
                    None
                }
            });

            // Fuse only on a back edge, where the op's result has no other uses. The fused op runs
            // after the other moves, so none of them may read its result or overwrite its inputs.
            let is_back_edge = to_bb.0 <= from_bb.0;
            let fuse_idx = can_fuse
                .and_then(|r| pending_moves.iter().position(|(src, _)| *src == r))
                .filter(|&idx| {
                    let latch = instructions.last().unwrap();
                    let result = pending_moves[idx].0;
                    let mut other_moves = pending_moves
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| *i != idx)
                        .map(|(_, m)| m);
                    let is_input =
                        |reg: usize| latch.operands[..2].contains(&OperandType::Register(reg));
                    is_back_edge
                        && other_moves.all(|(src, dst)| *src != result && !is_input(*dst))
                        && const_moves.iter().all(|(_, dst)| !is_input(*dst))
                });

            let latch_inst = fuse_idx.map(|idx| {
                let (_, dst_reg) = pending_moves.remove(idx);
                let mut latch_inst = instructions.pop().unwrap();
                latch_inst.operands[2] = OperandType::Register(dst_reg);
                latch_inst
            });

            // All phis of a block take their values at once, so a register must be read
            // before another move overwrites it. A cycle (a swap) goes through a scratch register.
            let mut scratch = None;
            while !pending_moves.is_empty() {
                let ready = pending_moves
                    .iter()
                    .position(|(_, dst)| pending_moves.iter().all(|(src, _)| src != dst));
                let (src_reg, dst_reg) = if let Some(idx) = ready {
                    pending_moves.remove(idx)
                } else {
                    let scratch_reg = *scratch.get_or_insert_with(|| {
                        *max_reg += 1;
                        *max_reg - 1
                    });
                    let blocked = pending_moves[0].1;
                    for (src, _) in &mut pending_moves {
                        if *src == blocked {
                            *src = scratch_reg;
                        }
                    }
                    (blocked, scratch_reg)
                };
                instructions.push(Instruction::new(
                    Opcode::LoadConst,
                    vec![
                        OperandType::Register(src_reg),
                        OperandType::Register(dst_reg),
                    ],
                ));
            }
            for (val, dst_reg) in const_moves {
                instructions.push(Instruction::new(
                    Opcode::LoadConst,
                    vec![OperandType::Constant(val), OperandType::Register(dst_reg)],
                ));
            }

            // Push the fused latch increment right before the jump!
            instructions.extend(latch_inst);
        }
    }

    fn emit_instruction(
        &self,
        inst: &SsaInst,
        regalloc: &RegAlloc,
        const_values: &HashMap<ValueId, LitVal>,
        global_fn_names: &HashMap<ValueId, String>,
        value_ops: &HashMap<ValueId, SsaOp>,
        types: Option<&HashMap<ValueId, Type>>,
        instructions: &mut Vec<Instruction>,
        max_reg: &mut usize,
    ) {
        if let Some(dst) = inst.dst {
            if const_values.contains_key(&dst) {
                return; // Folded constant or compile-time evaluated
            }
        }
        let dst_reg = inst.dst.map(|d| regalloc.get(d));

        match &inst.op {
            SsaOp::Const(_) => {
                // Constants do not generate virtual registers or load_const instructions directly!
            }
            SsaOp::Binary(op, left, right) => {
                let dst = dst_reg.expect("binary op requires dst");
                let l_const = const_values.get(left);
                let r_const = const_values.get(right);

                let is_int_val = |v: &ValueId| -> bool {
                    if let Some(lit) = const_values.get(v) {
                        return matches!(lit, LitVal::Int(_));
                    }
                    types
                        .and_then(|t| t.get(v))
                        .map(|ty| *ty == Type::Int)
                        .unwrap_or(false)
                };
                let is_float_val = |v: &ValueId| -> bool {
                    if let Some(lit) = const_values.get(v) {
                        return matches!(lit, LitVal::Float(_));
                    }
                    types
                        .and_then(|t| t.get(v))
                        .map(|ty| *ty == Type::Float)
                        .unwrap_or(false)
                };
                let is_string_val = |v: &ValueId| -> bool {
                    if let Some(lit) = const_values.get(v) {
                        return matches!(lit, LitVal::String(_));
                    }
                    types
                        .and_then(|t| t.get(v))
                        .map(|ty| *ty == Type::String)
                        .unwrap_or(false)
                };

                let is_int_op = is_int_val(left)
                    || is_int_val(right)
                    || inst.dst.map(|d| is_int_val(&d)).unwrap_or(false);
                let is_float_op = is_float_val(left)
                    || is_float_val(right)
                    || inst.dst.map(|d| is_float_val(&d)).unwrap_or(false);
                let is_string_op = is_string_val(left)
                    || is_string_val(right)
                    || inst.dst.map(|d| is_string_val(&d)).unwrap_or(false);

                let (opcode, op0, op1) = match op {
                    BinOp::Add => {
                        if is_string_op {
                            let op0 = if let Some(l) = l_const {
                                OperandType::Constant(lit_to_value(l))
                            } else {
                                OperandType::Register(regalloc.get(*left))
                            };
                            let op1 = if let Some(r) = r_const {
                                OperandType::Constant(lit_to_value(r))
                            } else {
                                OperandType::Register(regalloc.get(*right))
                            };
                            (Opcode::SConcatRRR, op0, op1)
                        } else if is_int_op {
                            if let Some(LitVal::Int(c)) = r_const {
                                (
                                    Opcode::IAddRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Int(*c)),
                                )
                            } else if let Some(LitVal::Int(c)) = l_const {
                                (
                                    Opcode::IAddRCR,
                                    OperandType::Register(regalloc.get(*right)),
                                    OperandType::Constant(Value::Int(*c)),
                                )
                            } else {
                                (
                                    Opcode::IAddRRR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else if is_float_op {
                            if let Some(LitVal::Float(c)) = r_const {
                                (
                                    Opcode::FAddRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Float(*c)),
                                )
                            } else if let Some(LitVal::Float(c)) = l_const {
                                (
                                    Opcode::FAddRCR,
                                    OperandType::Register(regalloc.get(*right)),
                                    OperandType::Constant(Value::Float(*c)),
                                )
                            } else {
                                (
                                    Opcode::FAddRRR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else {
                            let op0 = if let Some(l) = l_const {
                                OperandType::Constant(lit_to_value(l))
                            } else {
                                OperandType::Register(regalloc.get(*left))
                            };
                            let op1 = if let Some(r) = r_const {
                                OperandType::Constant(lit_to_value(r))
                            } else {
                                OperandType::Register(regalloc.get(*right))
                            };
                            (Opcode::Add, op0, op1)
                        }
                    }
                    BinOp::Sub => {
                        if is_int_op {
                            if let Some(LitVal::Int(c)) = r_const {
                                (
                                    Opcode::ISubRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Int(*c)),
                                )
                            } else if let Some(LitVal::Int(c)) = l_const {
                                (
                                    Opcode::ISubCRR,
                                    OperandType::Constant(Value::Int(*c)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            } else {
                                (
                                    Opcode::ISubRRR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else if is_float_op {
                            if let Some(LitVal::Float(c)) = r_const {
                                (
                                    Opcode::FSubRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Float(*c)),
                                )
                            } else if let Some(LitVal::Float(c)) = l_const {
                                (
                                    Opcode::FSubCRR,
                                    OperandType::Constant(Value::Float(*c)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            } else {
                                (
                                    Opcode::FSubRRR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else {
                            let op0 = if let Some(l) = l_const {
                                OperandType::Constant(lit_to_value(l))
                            } else {
                                OperandType::Register(regalloc.get(*left))
                            };
                            let op1 = if let Some(r) = r_const {
                                OperandType::Constant(lit_to_value(r))
                            } else {
                                OperandType::Register(regalloc.get(*right))
                            };
                            (Opcode::Sub, op0, op1)
                        }
                    }
                    BinOp::Mul => {
                        if is_int_op {
                            if let Some(LitVal::Int(c)) = r_const {
                                (
                                    Opcode::IMulRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Int(*c)),
                                )
                            } else if let Some(LitVal::Int(c)) = l_const {
                                (
                                    Opcode::IMulRCR,
                                    OperandType::Register(regalloc.get(*right)),
                                    OperandType::Constant(Value::Int(*c)),
                                )
                            } else {
                                (
                                    Opcode::IMulRRR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else if is_float_op {
                            if let Some(LitVal::Float(c)) = r_const {
                                (
                                    Opcode::FMulRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Float(*c)),
                                )
                            } else if let Some(LitVal::Float(c)) = l_const {
                                (
                                    Opcode::FMulRCR,
                                    OperandType::Register(regalloc.get(*right)),
                                    OperandType::Constant(Value::Float(*c)),
                                )
                            } else {
                                (
                                    Opcode::FMulRRR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else {
                            let op0 = if let Some(l) = l_const {
                                OperandType::Constant(lit_to_value(l))
                            } else {
                                OperandType::Register(regalloc.get(*left))
                            };
                            let op1 = if let Some(r) = r_const {
                                OperandType::Constant(lit_to_value(r))
                            } else {
                                OperandType::Register(regalloc.get(*right))
                            };
                            (Opcode::Mul, op0, op1)
                        }
                    }
                    BinOp::Div => {
                        if is_int_op {
                            if let Some(LitVal::Int(c)) = r_const {
                                (
                                    Opcode::IDivRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Int(*c)),
                                )
                            } else if let Some(LitVal::Int(c)) = l_const {
                                (
                                    Opcode::IDivCRR,
                                    OperandType::Constant(Value::Int(*c)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            } else {
                                (
                                    Opcode::Div,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else if is_float_op {
                            if let Some(LitVal::Float(c)) = r_const {
                                (
                                    Opcode::FDivRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Float(*c)),
                                )
                            } else if let Some(LitVal::Float(c)) = l_const {
                                (
                                    Opcode::FDivCRR,
                                    OperandType::Constant(Value::Float(*c)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            } else {
                                (
                                    Opcode::FDivRRR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else {
                            let op0 = if let Some(l) = l_const {
                                OperandType::Constant(lit_to_value(l))
                            } else {
                                OperandType::Register(regalloc.get(*left))
                            };
                            let op1 = if let Some(r) = r_const {
                                OperandType::Constant(lit_to_value(r))
                            } else {
                                OperandType::Register(regalloc.get(*right))
                            };
                            (Opcode::Div, op0, op1)
                        }
                    }
                    BinOp::Rem => {
                        if is_int_op {
                            if let Some(LitVal::Int(c)) = r_const {
                                (
                                    Opcode::IRemRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Int(*c)),
                                )
                            } else if let Some(LitVal::Int(c)) = l_const {
                                (
                                    Opcode::IRemCRR,
                                    OperandType::Constant(Value::Int(*c)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            } else {
                                (
                                    Opcode::Rem,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else {
                            let op0 = if let Some(l) = l_const {
                                OperandType::Constant(lit_to_value(l))
                            } else {
                                OperandType::Register(regalloc.get(*left))
                            };
                            let op1 = if let Some(r) = r_const {
                                OperandType::Constant(lit_to_value(r))
                            } else {
                                OperandType::Register(regalloc.get(*right))
                            };
                            (Opcode::Rem, op0, op1)
                        }
                    }
                    BinOp::Gt => {
                        if is_int_op {
                            if let Some(LitVal::Int(c)) = r_const {
                                (
                                    Opcode::IGtRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Int(*c)),
                                )
                            } else if let Some(LitVal::Int(c)) = l_const {
                                (
                                    Opcode::IGtCRR,
                                    OperandType::Constant(Value::Int(*c)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            } else {
                                (
                                    Opcode::IGtRRR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else if is_float_op {
                            if let Some(LitVal::Float(c)) = r_const {
                                (
                                    Opcode::FGtRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Float(*c)),
                                )
                            } else if let Some(LitVal::Float(c)) = l_const {
                                (
                                    Opcode::FLtRCR,
                                    OperandType::Register(regalloc.get(*right)),
                                    OperandType::Constant(Value::Float(*c)),
                                )
                            } else {
                                (
                                    Opcode::FGtRRR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else {
                            let op0 = if let Some(l) = l_const {
                                OperandType::Constant(lit_to_value(l))
                            } else {
                                OperandType::Register(regalloc.get(*left))
                            };
                            let op1 = if let Some(r) = r_const {
                                OperandType::Constant(lit_to_value(r))
                            } else {
                                OperandType::Register(regalloc.get(*right))
                            };
                            (Opcode::Gt, op0, op1)
                        }
                    }
                    BinOp::Lt => {
                        if is_int_op {
                            if let Some(LitVal::Int(c)) = r_const {
                                (
                                    Opcode::ILtRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Int(*c)),
                                )
                            } else if let Some(LitVal::Int(c)) = l_const {
                                (
                                    Opcode::ILtCRR,
                                    OperandType::Constant(Value::Int(*c)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            } else {
                                (
                                    Opcode::ILtRRR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else if is_float_op {
                            if let Some(LitVal::Float(c)) = r_const {
                                (
                                    Opcode::FLtRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Float(*c)),
                                )
                            } else if let Some(LitVal::Float(c)) = l_const {
                                (
                                    Opcode::FGtRCR,
                                    OperandType::Register(regalloc.get(*right)),
                                    OperandType::Constant(Value::Float(*c)),
                                )
                            } else {
                                (
                                    Opcode::FLtRRR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else {
                            let op0 = if let Some(l) = l_const {
                                OperandType::Constant(lit_to_value(l))
                            } else {
                                OperandType::Register(regalloc.get(*left))
                            };
                            let op1 = if let Some(r) = r_const {
                                OperandType::Constant(lit_to_value(r))
                            } else {
                                OperandType::Register(regalloc.get(*right))
                            };
                            (Opcode::Lt, op0, op1)
                        }
                    }
                    BinOp::Eq => {
                        if is_int_op {
                            if let Some(LitVal::Int(c)) = r_const {
                                (
                                    Opcode::IEqRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Int(*c)),
                                )
                            } else if let Some(LitVal::Int(c)) = l_const {
                                (
                                    Opcode::IEqRCR,
                                    OperandType::Register(regalloc.get(*right)),
                                    OperandType::Constant(Value::Int(*c)),
                                )
                            } else {
                                (
                                    Opcode::IEqRRR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else if is_float_op {
                            if let Some(LitVal::Float(c)) = r_const {
                                (
                                    Opcode::FEqRCR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Constant(Value::Float(*c)),
                                )
                            } else if let Some(LitVal::Float(c)) = l_const {
                                (
                                    Opcode::FEqRCR,
                                    OperandType::Register(regalloc.get(*right)),
                                    OperandType::Constant(Value::Float(*c)),
                                )
                            } else {
                                (
                                    Opcode::FEqRRR,
                                    OperandType::Register(regalloc.get(*left)),
                                    OperandType::Register(regalloc.get(*right)),
                                )
                            }
                        } else {
                            let op0 = if let Some(l) = l_const {
                                OperandType::Constant(lit_to_value(l))
                            } else {
                                OperandType::Register(regalloc.get(*left))
                            };
                            let op1 = if let Some(r) = r_const {
                                OperandType::Constant(lit_to_value(r))
                            } else {
                                OperandType::Register(regalloc.get(*right))
                            };
                            (Opcode::Eq, op0, op1)
                        }
                    }
                    BinOp::NotEq => {
                        let op0 = if let Some(l) = l_const {
                            OperandType::Constant(lit_to_value(l))
                        } else {
                            OperandType::Register(regalloc.get(*left))
                        };
                        let op1 = if let Some(r) = r_const {
                            OperandType::Constant(lit_to_value(r))
                        } else {
                            OperandType::Register(regalloc.get(*right))
                        };
                        (Opcode::Neq, op0, op1)
                    }
                    BinOp::LtEq => {
                        let op0 = if let Some(l) = l_const {
                            OperandType::Constant(lit_to_value(l))
                        } else {
                            OperandType::Register(regalloc.get(*left))
                        };
                        let op1 = if let Some(r) = r_const {
                            OperandType::Constant(lit_to_value(r))
                        } else {
                            OperandType::Register(regalloc.get(*right))
                        };
                        (Opcode::Le, op0, op1)
                    }
                    BinOp::GtEq => {
                        let op0 = if let Some(l) = l_const {
                            OperandType::Constant(lit_to_value(l))
                        } else {
                            OperandType::Register(regalloc.get(*left))
                        };
                        let op1 = if let Some(r) = r_const {
                            OperandType::Constant(lit_to_value(r))
                        } else {
                            OperandType::Register(regalloc.get(*right))
                        };
                        (Opcode::Ge, op0, op1)
                    }
                    BinOp::And => {
                        let op0 = if let Some(l) = l_const {
                            OperandType::Constant(lit_to_value(l))
                        } else {
                            OperandType::Register(regalloc.get(*left))
                        };
                        let op1 = if let Some(r) = r_const {
                            OperandType::Constant(lit_to_value(r))
                        } else {
                            OperandType::Register(regalloc.get(*right))
                        };
                        (Opcode::And, op0, op1)
                    }
                    BinOp::Or => {
                        let op0 = if let Some(l) = l_const {
                            OperandType::Constant(lit_to_value(l))
                        } else {
                            OperandType::Register(regalloc.get(*left))
                        };
                        let op1 = if let Some(r) = r_const {
                            OperandType::Constant(lit_to_value(r))
                        } else {
                            OperandType::Register(regalloc.get(*right))
                        };
                        (Opcode::Or, op0, op1)
                    }
                };

                instructions.push(Instruction::new(
                    opcode,
                    vec![op0, op1, OperandType::Register(dst)],
                ));
            }
            SsaOp::Unary(op, val) => {
                let dst = dst_reg.expect("unary op requires dst");
                let v_op = if let Some(lit) = const_values.get(val) {
                    OperandType::Constant(lit_to_value(lit))
                } else {
                    OperandType::Register(regalloc.get(*val))
                };
                match op {
                    UnaryOp::Not => {
                        instructions.push(Instruction::new(
                            Opcode::Not,
                            vec![v_op, OperandType::Register(dst)],
                        ));
                    }
                    UnaryOp::Neg => {
                        instructions.push(Instruction::new(
                            Opcode::Sub,
                            vec![
                                OperandType::Constant(Value::Int(0)),
                                v_op,
                                OperandType::Register(dst),
                            ],
                        ));
                    }
                }
            }
            SsaOp::Call { callee, args } => {
                let primitive_format = if args.len() == 1 {
                    match value_ops.get(callee) {
                        Some(SsaOp::FieldAccess { base, field }) if field == "format" => types
                            .and_then(|types| types.get(base))
                            .filter(|ty| {
                                matches!(ty, Type::Int | Type::Float | Type::Bool | Type::String)
                            })
                            .map(|_| (*base, args[0])),
                        _ => None,
                    }
                } else {
                    None
                };

                if let Some((receiver, spec)) = primitive_format {
                    let dst = dst_reg.expect("primitive format call requires dst");
                    let receiver_op = if let Some(lit) = const_values.get(&receiver) {
                        OperandType::Constant(lit_to_value(lit))
                    } else {
                        OperandType::Register(regalloc.get(receiver))
                    };
                    let spec_op = if let Some(lit) = const_values.get(&spec) {
                        OperandType::Constant(lit_to_value(lit))
                    } else {
                        OperandType::Register(regalloc.get(spec))
                    };
                    instructions.push(Instruction::new(
                        Opcode::FormatValue,
                        vec![receiver_op, spec_op, OperandType::Register(dst)],
                    ));
                } else if let Some(fn_name) = global_fn_names.get(callee) {
                    if fn_name == "len" && args.len() == 1 {
                        let dst = dst_reg.unwrap_or_else(|| {
                        *max_reg += 1;
                        *max_reg - 1
                    });
                        let arr_op = if let Some(lit) = const_values.get(&args[0]) {
                            OperandType::Constant(lit_to_value(lit))
                        } else {
                            OperandType::Register(regalloc.get(args[0]))
                        };
                        instructions.push(Instruction::new(
                            Opcode::ArrayLen,
                            vec![arr_op, OperandType::Register(dst)],
                        ));
                    } else if fn_name == "share" && args.len() == 1 {
                        let dst = dst_reg.unwrap_or_else(|| {
                            *max_reg += 1;
                            *max_reg - 1
                        });
                        let item = match types.and_then(|types| types.get(&args[0])) {
                            Some(Type::FloatArray) => Ty::Float,
                            Some(Type::Array(item)) if **item == Type::Float => Ty::Float,
                            Some(Type::IntArray) => Ty::Int,
                            Some(Type::Array(item)) if **item == Type::Int => Ty::Int,
                            Some(Type::Array(item)) if **item == Type::Bool => Ty::Bool,
                            // A struct: the VM takes its layout from the value.
                            Some(Type::Record { .. }) => Ty::Any,
                            // Type inference has made sure that it is one of these.
                            _ => unreachable!("share of an array without a type"),
                        };
                        instructions.push(Instruction::new(
                            Opcode::Share,
                            vec![
                                OperandType::Register(regalloc.get(args[0])),
                                OperandType::Type(item),
                                OperandType::Register(dst),
                            ],
                        ));
                    } else {
                        let callee_op = OperandType::Function(fn_name.clone());
                        let dst = dst_reg.unwrap_or_else(|| {
                        *max_reg += 1;
                        *max_reg - 1
                    });
                        let mut operands = Vec::with_capacity(3 + args.len());
                        operands.push(callee_op);
                        operands.push(OperandType::Offset(args.len() as i64));
                        for a in args {
                            if let Some(lit) = const_values.get(a) {
                                operands.push(OperandType::Constant(lit_to_value(lit)));
                            } else {
                                operands.push(OperandType::Register(regalloc.get(*a)));
                            }
                        }
                        operands.push(OperandType::Register(dst));
                        instructions.push(Instruction::new(Opcode::Call, operands));
                    }
                } else {
                    let callee_op = OperandType::Register(regalloc.get(*callee));
                    let dst = dst_reg.unwrap_or_else(|| {
                        *max_reg += 1;
                        *max_reg - 1
                    });
                    let mut operands = Vec::with_capacity(3 + args.len());
                    operands.push(callee_op);
                    operands.push(OperandType::Offset(args.len() as i64));
                    for a in args {
                        if let Some(lit) = const_values.get(a) {
                            operands.push(OperandType::Constant(lit_to_value(lit)));
                        } else {
                            operands.push(OperandType::Register(regalloc.get(*a)));
                        }
                    }
                    operands.push(OperandType::Register(dst));
                    instructions.push(Instruction::new(Opcode::Call, operands));
                }
            }
            SsaOp::GlobalRef(name) => {
                let dst = dst_reg.expect("global ref requires dst");
                let operand = self
                    .type_prototypes
                    .get(name)
                    .map(|prototype| OperandType::Property(prototype.clone()))
                    .unwrap_or_else(|| OperandType::Function(name.clone()));
                instructions.push(Instruction::new(
                    Opcode::LoadConst,
                    vec![operand, OperandType::Register(dst)],
                ));
            }
            SsaOp::QualifiedGlobal(path) => {
                let dst = dst_reg.expect("qualified global requires dst");
                let full_name = resolve_qualified_name(path);
                instructions.push(Instruction::new(
                    Opcode::LoadConst,
                    vec![OperandType::Function(full_name), OperandType::Register(dst)],
                ));
            }
            SsaOp::Atom(name) => {
                let dst = dst_reg.expect("atom requires dst");
                instructions.push(Instruction::new(
                    Opcode::LoadConst,
                    vec![
                        OperandType::Constant(Value::String(format!(":{}", name))),
                        OperandType::Register(dst),
                    ],
                ));
            }
            SsaOp::Upvalue(idx) => {
                let dst = dst_reg.expect("upvalue requires dst");
                instructions.push(Instruction::new(
                    Opcode::LoadConst,
                    vec![OperandType::Captured(*idx), OperandType::Register(dst)],
                ));
            }
            SsaOp::StoreUpvalue { index, val } => {
                let v_op = if let Some(lit) = const_values.get(val) {
                    OperandType::Constant(lit_to_value(lit))
                } else {
                    OperandType::Register(regalloc.get(*val))
                };
                instructions.push(Instruction::new(
                    Opcode::LoadConst,
                    vec![v_op, OperandType::Captured(*index)],
                ));
            }
            SsaOp::MakeEnv(captured_values) => {
                let dst = dst_reg.expect("make_env requires dst");
                let mut captured_regs = Vec::with_capacity(captured_values.len());
                for v in captured_values {
                    if let Some(r) = regalloc.get_opt(*v) {
                        captured_regs.push(r);
                    } else if let Some(lit) = const_values.get(v) {
                        let r = *max_reg;
                        *max_reg += 1;
                        instructions.push(Instruction::new(
                            Opcode::LoadConst,
                            vec![
                                OperandType::Constant(lit_to_value(lit)),
                                OperandType::Register(r),
                            ],
                        ));
                        captured_regs.push(r);
                    } else {
                        captured_regs.push(regalloc.get(*v));
                    }
                }
                instructions.push(Instruction::new(
                    Opcode::MakeEnv,
                    vec![
                        OperandType::Register(dst),
                        OperandType::RegisterList(captured_regs),
                    ],
                ));
            }
            SsaOp::MakeClosure { func, env } => {
                let dst = dst_reg.expect("make_closure requires dst");
                let env_reg = if let Some(e) = env {
                    regalloc.get(*e)
                } else {
                    let r = *max_reg;
                    *max_reg += 1;
                    instructions.push(Instruction::new(
                        Opcode::MakeEnv,
                        vec![OperandType::Register(r), OperandType::RegisterList(vec![])],
                    ));
                    r
                };

                instructions.push(Instruction::new(
                    Opcode::MakeClosure,
                    vec![
                        OperandType::Function(func.clone()),
                        OperandType::Register(env_reg),
                        OperandType::Register(dst),
                    ],
                ));
            }
            SsaOp::MakeEnum {
                enum_name,
                variant_name,
                args,
            } => {
                let dst = dst_reg.expect("enum constructor requires dst");
                let mut arg_regs = Vec::with_capacity(args.len());
                for arg in args {
                    if let Some(reg) = regalloc.get_opt(*arg) {
                        arg_regs.push(reg);
                    } else if let Some(lit) = const_values.get(arg) {
                        let reg = *max_reg;
                        *max_reg += 1;
                        instructions.push(Instruction::new(
                            Opcode::LoadConst,
                            vec![
                                OperandType::Constant(lit_to_value(lit)),
                                OperandType::Register(reg),
                            ],
                        ));
                        arg_regs.push(reg);
                    } else {
                        arg_regs.push(regalloc.get(*arg));
                    }
                }
                instructions.push(Instruction::new(
                    Opcode::EMakeEnum,
                    vec![
                        OperandType::Constant(Value::String(
                            self.type_prototypes
                                .get(enum_name)
                                .cloned()
                                .unwrap_or_else(|| enum_name.clone()),
                        )),
                        OperandType::Constant(Value::String(variant_name.clone())),
                        OperandType::RegisterList(arg_regs),
                        OperandType::Register(dst),
                    ],
                ));
            }
            SsaOp::FieldAccess { base, field } => {
                let dst = dst_reg.expect("field access requires dst");
                let base_op = if let Some(lit) = const_values.get(base) {
                    OperandType::Constant(lit_to_value(lit))
                } else {
                    OperandType::Register(regalloc.get(*base))
                };
                instructions.push(Instruction::new(
                    Opcode::GetProp,
                    vec![
                        base_op,
                        OperandType::Property(field.clone()),
                        OperandType::Register(dst),
                    ],
                ));
            }
            SsaOp::StoreField { base, field, val } => {
                let b_reg = regalloc.get(*base);
                let val_op = if let Some(lit) = const_values.get(val) {
                    OperandType::Constant(lit_to_value(lit))
                } else {
                    OperandType::Register(regalloc.get(*val))
                };
                instructions.push(Instruction::new(
                    Opcode::SetProp,
                    vec![
                        OperandType::Register(b_reg),
                        OperandType::Property(field.clone()),
                        val_op,
                    ],
                ));
            }
            SsaOp::Index { base, index } => {
                let dst = dst_reg.expect("index requires dst");
                let b_reg = regalloc.get(*base);
                let idx_op = if let Some(lit) = const_values.get(index) {
                    OperandType::Constant(lit_to_value(lit))
                } else {
                    OperandType::Register(regalloc.get(*index))
                };
                let is_int_arr = types
                    .and_then(|t| t.get(base))
                    .map(|t| match t {
                        Type::IntArray => true,
                        Type::Array(elem) => **elem == Type::Int,
                        _ => false,
                    })
                    .unwrap_or(false);
                let opcode = if is_int_arr {
                    Opcode::IArrayGet
                } else {
                    Opcode::GetIndex
                };
                instructions.push(Instruction::new(
                    opcode,
                    vec![
                        OperandType::Register(b_reg),
                        idx_op,
                        OperandType::Register(dst),
                    ],
                ));
            }
            SsaOp::StoreIndex { base, index, val } => {
                let b_reg = regalloc.get(*base);
                let idx_op = if let Some(lit) = const_values.get(index) {
                    OperandType::Constant(lit_to_value(lit))
                } else {
                    OperandType::Register(regalloc.get(*index))
                };
                let v_op = if let Some(lit) = const_values.get(val) {
                    OperandType::Constant(lit_to_value(lit))
                } else {
                    OperandType::Register(regalloc.get(*val))
                };
                let is_int_arr = types
                    .and_then(|t| t.get(base))
                    .map(|t| match t {
                        Type::IntArray => true,
                        Type::Array(elem) => **elem == Type::Int,
                        _ => false,
                    })
                    .unwrap_or(false);
                let opcode = if is_int_arr {
                    Opcode::IArraySet
                } else {
                    Opcode::ArraySet
                };
                instructions.push(Instruction::new(
                    opcode,
                    vec![OperandType::Register(b_reg), idx_op, v_op],
                ));
            }
            SsaOp::ArrayLit(elems) => {
                let dst = dst_reg.expect("array lit requires dst");
                let is_int_arr = types
                    .and_then(|t| inst.dst.and_then(|d| t.get(&d)))
                    .map(|t| *t == Type::IntArray)
                    .unwrap_or(false);
                let is_float_arr = types
                    .and_then(|t| inst.dst.and_then(|d| t.get(&d)))
                    .map(|t| *t == Type::FloatArray)
                    .unwrap_or(false);

                if is_float_arr {
                    let all_float_consts = !elems.is_empty()
                        && elems
                            .iter()
                            .all(|e| matches!(const_values.get(e), Some(LitVal::Float(_))));
                    if all_float_consts {
                        let floats: Vec<f64> = elems
                            .iter()
                            .map(|e| match const_values.get(e).unwrap() {
                                LitVal::Float(f) => *f,
                                _ => unreachable!(),
                            })
                            .collect();
                        instructions.push(Instruction::new(
                            Opcode::LoadConst,
                            vec![
                                OperandType::Constant(Value::FloatArray(Arc::new(RwLock::new(
                                    floats,
                                )))),
                                OperandType::Register(dst),
                            ],
                        ));
                    } else {
                        let scratch = *max_reg;
                        *max_reg += 1;
                        instructions.push(Instruction::new(
                            Opcode::LoadConst,
                            vec![
                                OperandType::Constant(Value::Int(elems.len() as i64)),
                                OperandType::Register(scratch),
                            ],
                        ));
                        instructions.push(Instruction::new(
                            Opcode::NewFloatArray,
                            vec![OperandType::Register(scratch), OperandType::Register(dst)],
                        ));
                        for (i, elem) in elems.iter().enumerate() {
                            let val_op = if let Some(lit) = const_values.get(elem) {
                                OperandType::Constant(lit_to_value(lit))
                            } else {
                                OperandType::Register(regalloc.get(*elem))
                            };
                            instructions.push(Instruction::new(
                                Opcode::FArraySet,
                                vec![
                                    OperandType::Register(dst),
                                    OperandType::Constant(Value::Int(i as i64)),
                                    val_op,
                                ],
                            ));
                        }
                    }
                } else if is_int_arr {
                    let all_int_consts = !elems.is_empty()
                        && elems
                            .iter()
                            .all(|e| matches!(const_values.get(e), Some(LitVal::Int(_))));
                    if all_int_consts {
                        let ints: Vec<i64> = elems
                            .iter()
                            .map(|e| match const_values.get(e).unwrap() {
                                LitVal::Int(i) => *i,
                                _ => unreachable!(),
                            })
                            .collect();
                        instructions.push(Instruction::new(
                            Opcode::LoadConst,
                            vec![
                                OperandType::Constant(Value::IntArray(Arc::new(RwLock::new(ints)))),
                                OperandType::Register(dst),
                            ],
                        ));
                    } else {
                        let scratch = *max_reg;
                        *max_reg += 1;
                        instructions.push(Instruction::new(
                            Opcode::LoadConst,
                            vec![
                                OperandType::Constant(Value::Int(elems.len() as i64)),
                                OperandType::Register(scratch),
                            ],
                        ));
                        instructions.push(Instruction::new(
                            Opcode::NewIntArray,
                            vec![OperandType::Register(scratch), OperandType::Register(dst)],
                        ));
                        for (i, elem) in elems.iter().enumerate() {
                            let val_op = if let Some(lit) = const_values.get(elem) {
                                OperandType::Constant(lit_to_value(lit))
                            } else {
                                OperandType::Register(regalloc.get(*elem))
                            };
                            instructions.push(Instruction::new(
                                Opcode::IArraySet,
                                vec![
                                    OperandType::Register(dst),
                                    OperandType::Constant(Value::Int(i as i64)),
                                    val_op,
                                ],
                            ));
                        }
                    }
                } else {
                    // Normal mixed array (e.g. [1, 2, 3.0, 4] or generic Array): stays a normal mixed array!
                    let mut reg_list = Vec::with_capacity(elems.len());
                    for e in elems {
                        if let Some(r) = regalloc.get_opt(*e) {
                            reg_list.push(r);
                        } else if let Some(lit) = const_values.get(e) {
                            let r = *max_reg;
                            *max_reg += 1;
                            instructions.push(Instruction::new(
                                Opcode::LoadConst,
                                vec![
                                    OperandType::Constant(lit_to_value(lit)),
                                    OperandType::Register(r),
                                ],
                            ));
                            reg_list.push(r);
                        } else {
                            reg_list.push(regalloc.get(*e));
                        }
                    }
                    instructions.push(Instruction::new(
                        Opcode::MakeEnv,
                        vec![
                            OperandType::Register(dst),
                            OperandType::RegisterList(reg_list),
                        ],
                    ));
                }
            }
            SsaOp::TupleLit(elems) => {
                let dst = dst_reg.expect("tuple lit requires dst");
                let mut reg_list = Vec::with_capacity(elems.len());
                for e in elems {
                    if let Some(r) = regalloc.get_opt(*e) {
                        reg_list.push(r);
                    } else if let Some(lit) = const_values.get(e) {
                        let r = *max_reg;
                        *max_reg += 1;
                        instructions.push(Instruction::new(
                            Opcode::LoadConst,
                            vec![
                                OperandType::Constant(lit_to_value(lit)),
                                OperandType::Register(r),
                            ],
                        ));
                        reg_list.push(r);
                    } else {
                        reg_list.push(regalloc.get(*e));
                    }
                }
                instructions.push(Instruction::new(
                    Opcode::MakeEnv,
                    vec![
                        OperandType::Register(dst),
                        OperandType::RegisterList(reg_list),
                    ],
                ));
            }
            SsaOp::NewObject {
                prototype,
                fields,
                args,
                ..
            } => {
                let dst = dst_reg.expect("new object requires dst");
                let mut registers = Vec::with_capacity(fields.len());
                for index in 0..fields.len() {
                    let arg = args.get(index);
                    if let Some(register) = arg.and_then(|arg| regalloc.get_opt(*arg)) {
                        registers.push(register);
                        continue;
                    }
                    let value = match arg.and_then(|arg| const_values.get(arg)) {
                        Some(lit) => lit_to_value(lit),
                        None => Value::Nil,
                    };
                    let register = *max_reg;
                    *max_reg += 1;
                    instructions.push(Instruction::new(
                        Opcode::LoadConst,
                        vec![OperandType::Constant(value), OperandType::Register(register)],
                    ));
                    registers.push(register);
                }
                instructions.push(Instruction::new(
                    Opcode::NewStruct,
                    vec![
                        OperandType::Property(prototype.clone()),
                        OperandType::RegisterList(registers),
                        OperandType::Register(dst),
                    ],
                ));
            }
            SsaOp::RecordLit(fields) => {
                let dst = dst_reg.expect("record literal requires dst");
                instructions.push(Instruction::new(
                    Opcode::NewObject,
                    vec![OperandType::Register(dst)],
                ));
                for (field, val_id) in fields {
                    let value = if let Some(lit) = const_values.get(val_id) {
                        OperandType::Constant(lit_to_value(lit))
                    } else {
                        OperandType::Register(regalloc.get(*val_id))
                    };
                    instructions.push(Instruction::new(
                        Opcode::SetProp,
                        vec![
                            OperandType::Register(dst),
                            OperandType::Property(field.clone()),
                            value,
                        ],
                    ));
                }
            }
            SsaOp::Spawn { callee, args } => {
                let dst = dst_reg.expect("spawn requires dst");
                let callee_op = if let Some(fn_name) = global_fn_names.get(callee) {
                    OperandType::Function(fn_name.clone())
                } else {
                    OperandType::Register(regalloc.get(*callee))
                };
                let mut operands = vec![callee_op, OperandType::Offset(args.len() as i64)];
                for a in args {
                    if let Some(lit) = const_values.get(a) {
                        operands.push(OperandType::Constant(lit_to_value(lit)));
                    } else {
                        operands.push(OperandType::Register(regalloc.get(*a)));
                    }
                }
                operands.push(OperandType::Register(dst));
                instructions.push(Instruction::new(Opcode::Spawn, operands));
            }
            SsaOp::Send { receiver, message } => {
                let r_op = if let Some(lit) = const_values.get(receiver) {
                    OperandType::Constant(lit_to_value(lit))
                } else {
                    OperandType::Register(regalloc.get(*receiver))
                };
                let m_op = if let Some(lit) = const_values.get(message) {
                    OperandType::Constant(lit_to_value(lit))
                } else {
                    OperandType::Register(regalloc.get(*message))
                };
                instructions.push(Instruction::new(Opcode::Send, vec![r_op, m_op]));
            }
            SsaOp::Receive => {
                let dst = dst_reg.expect("receive requires dst");
                instructions.push(Instruction::new(
                    Opcode::Receive,
                    vec![OperandType::Register(dst)],
                ));
            }
            SsaOp::RecvStart => instructions.push(Instruction::new(Opcode::RecvStart, vec![])),
            SsaOp::RecvNext => instructions.push(Instruction::new(Opcode::RecvNext, vec![])),
            SsaOp::RecvTake => instructions.push(Instruction::new(Opcode::RecvTake, vec![])),
            SsaOp::RecvHas | SsaOp::RecvPeek => {
                let dst = dst_reg.expect("recv_has and recv_peek require dst");
                let opcode = if matches!(inst.op, SsaOp::RecvHas) { Opcode::RecvHas } else { Opcode::RecvPeek };
                instructions.push(Instruction::new(opcode, vec![OperandType::Register(dst)]));
            }
            SsaOp::RecvWait(after) => {
                let dst = dst_reg.expect("recv_wait requires dst");
                let after = match after {
                    Some(after) => match const_values.get(after) {
                        Some(lit) => OperandType::Constant(lit_to_value(lit)),
                        None => OperandType::Register(regalloc.get(*after)),
                    },
                    None => OperandType::Constant(Value::Nil),
                };
                instructions.push(Instruction::new(Opcode::RecvWait, vec![after, OperandType::Register(dst)]));
            }
            SsaOp::This => {
                let dst = dst_reg.expect("this requires dst");
                instructions.push(Instruction::new(
                    Opcode::LoadConst,
                    vec![OperandType::This, OperandType::Register(dst)],
                ));
            }
            SsaOp::BuildString(parts) => {
                let dst = dst_reg.expect("build_string requires dst");
                let mut operands = Vec::with_capacity(parts.len() + 1);
                for part in parts {
                    match part {
                        StringPartValue::Literal(s) => {
                            operands.push(OperandType::Constant(Value::String(s.clone())));
                        }
                        StringPartValue::Value(v) => {
                            if let Some(lit) = const_values.get(v) {
                                match lit {
                                    LitVal::String(s) => operands
                                        .push(OperandType::Constant(Value::String(s.clone()))),
                                    LitVal::Int(i) => {
                                        operands.push(OperandType::Constant(Value::Int(*i)))
                                    }
                                    LitVal::Float(f) => {
                                        operands.push(OperandType::Constant(Value::Float(*f)))
                                    }
                                    LitVal::Bool(b) => {
                                        operands.push(OperandType::Constant(Value::Bool(*b)))
                                    }
                                    LitVal::Unit | LitVal::Nil => {
                                        operands.push(OperandType::Constant(Value::Nil))
                                    }
                                }
                            } else {
                                operands.push(OperandType::Register(regalloc.get(*v)));
                            }
                        }
                    }
                }
                operands.push(OperandType::Register(dst));
                instructions.push(Instruction::new(Opcode::BuildString, operands));
            }
            SsaOp::FormatValue { val, spec } => {
                let dst = dst_reg.expect("FormatValue requires dst register");
                let val_op = if let Some(lit) = const_values.get(val) {
                    OperandType::Constant(lit_to_value(lit))
                } else {
                    OperandType::Register(regalloc.get(*val))
                };
                let mut operands = vec![val_op];
                if let Some(spec_id) = spec {
                    let spec_op = if let Some(lit) = const_values.get(spec_id) {
                        OperandType::Constant(lit_to_value(lit))
                    } else {
                        OperandType::Register(regalloc.get(*spec_id))
                    };
                    operands.push(spec_op);
                }
                operands.push(OperandType::Register(dst));
                instructions.push(Instruction::new(Opcode::FormatValue, operands));
            }
        }
    }

    fn lower_pattern(
        &self,
        pat: &PatternNode,
        regalloc: &RegAlloc,
        binding_regs: &HashMap<String, usize>,
    ) -> Pattern {
        match pat {
            PatternNode::Wildcard(_) => Pattern::Wildcard,
            PatternNode::Bind(name, _) => Pattern::Bind(
                *binding_regs
                    .get(name)
                    .expect("pattern binding must have an allocated register"),
            ),
            PatternNode::Literal(lit, _) => {
                let val = match lit {
                    LitVal::Int(i) => Value::Int(*i),
                    LitVal::Float(f) => Value::Float(*f),
                    LitVal::Bool(b) => Value::Bool(*b),
                    LitVal::String(s) => Value::String(s.clone()),
                    LitVal::Nil | LitVal::Unit => Value::Nil,
                };
                Pattern::Literal(val)
            }
            PatternNode::Struct { name, fields, .. } => {
                let mut properties = Vec::new();
                if let Some(name) = name {
                    let compiled_name = self
                        .type_prototypes
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| name.clone());
                    properties.push((
                        "@".to_string(),
                        Pattern::Literal(Value::String(compiled_name)),
                    ));
                }
                for structpattern in fields {
                    match structpattern {
                        StructPatternNode::Shorthand { key, .. } => {
                            let reg = binding_regs.get(key).expect(
                                "struct pattern shorthand binding must have an allocated register",
                            );
                            properties.push((key.clone(), Pattern::Bind(*reg)));
                        }
                        StructPatternNode::KeyValue {
                            key,
                            value: pattern_node,
                            ..
                        } => {
                            let pattern = self.lower_pattern(&pattern_node, regalloc, binding_regs);
                            properties.push((key.clone(), pattern));
                        }
                    }
                }

                Pattern::Object(properties)
            }
            PatternNode::Tuple(elems, _) => Pattern::Tuple(
                elems
                    .iter()
                    .map(|elem| self.lower_pattern(elem, regalloc, binding_regs))
                    .collect(),
            ),
            PatternNode::Range {
                start,
                end,
                inclusive,
                ..
            } => {
                let start_val = start.as_ref().and_then(|e| match e.as_ref() {
                    crate::syntax::cst::Expr::Literal(LitVal::Int(i), _) => Some(*i),
                    _ => None,
                });
                let end_val = end.as_ref().and_then(|e| match e.as_ref() {
                    crate::syntax::cst::Expr::Literal(LitVal::Int(i), _) => Some(*i),
                    _ => None,
                });
                Pattern::IntRange(start_val, end_val, *inclusive)
            }
            PatternNode::Array { segments, .. } => {
                let segs = segments
                    .iter()
                    .map(|s| match s {
                        crate::syntax::cst::PatternSegment::Element(p) => {
                            ListSegment::Element(self.lower_pattern(p, regalloc, binding_regs))
                        }
                        crate::syntax::cst::PatternSegment::BindList(name, _) => {
                            ListSegment::BindList(
                                *binding_regs
                                    .get(name)
                                    .expect("list pattern binding must have an allocated register"),
                            )
                        }
                        crate::syntax::cst::PatternSegment::WildcardList(_) => {
                            ListSegment::WildcardList
                        }
                    })
                    .collect();
                Pattern::Array(ArrayPattern { segments: segs })
            }
            PatternNode::EnumVariant { name, args, .. } => {
                if let Some(fields) = self.struct_fields.get(name) {
                    if fields.len() != args.len() {
                        return Pattern::Literal(Value::Bool(false));
                    }
                    return Pattern::Object(
                        fields
                            .iter()
                            .zip(args)
                            .map(|(field, arg)| {
                                (
                                    field.clone(),
                                    self.lower_pattern(arg, regalloc, binding_regs),
                                )
                            })
                            .collect(),
                    );
                }
                let clean_name = name.strip_prefix(':').unwrap_or(name);
                let mut properties = vec![(
                    "@@".to_string(),
                    Pattern::Literal(Value::String(clean_name.to_string())),
                )];
                if let Some(enum_name) = self.enum_variants.get(clean_name) {
                    properties.push((
                        "@".to_string(),
                        Pattern::Literal(Value::String(enum_name.clone())),
                    ));
                }
                properties.extend(args.iter().enumerate().map(|(index, arg)| {
                    (
                        format!("@payload_{}", index),
                        self.lower_pattern(arg, regalloc, binding_regs),
                    )
                }));
                Pattern::Object(properties)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::build_ssa_program;
    use crate::sema::resolve;
    use crate::syntax::parse;
    use vmm::vm::IonVM;

    #[test]
    fn string_addition_uses_string_concat_opcode() {
        let src = r#"
        fn process_data(tag: String) -> String:
            return "[RESULT]" + tag
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = crate::TypeInferrer::new();
        let types = inferrer.infer_program(&ssa).expect("types inferred");
        let bytecode = CodeEmitter::emit_program_with_types(&ssa, Some(&types));
        let function = bytecode
            .functions
            .iter()
            .find(|function| function.name.ends_with("process_data"))
            .expect("process_data emitted");

        assert!(
            function
                .instructions
                .iter()
                .any(|instruction| instruction.opcode == Opcode::SConcatRRR)
        );
    }

    #[test]
    fn test_struct_constructor_uses_shared_prototype_and_compiled_methods() {
        let src = r#"
        struct Point: {
            x: Int,
            y: Int,
        }

        impl Point: {
            fn describe() -> String: {
                return "Point prototype method ${self.x}";
            }
        }

        impl ToString for Point: {
            fn to_string() -> String: {
                return "Point ${self.x}";
            }
        }

        fn main() -> String: {
            let point = Point(40, 2);
            return point.describe();
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = crate::TypeInferrer::new();
        inferrer.register_program_declarations(&resolved, &module);
        let types = inferrer.infer_program(&ssa).expect("types inferred");
        let bytecode = CodeEmitter::emit_program_with_types(&ssa, Some(&types));

        assert_eq!(resolved.structs.len(), 1);
        assert_eq!(resolved.structs[0].compiled_name, "<memory>.Point");
        {
            let (prototype_name, prototype) = bytecode
                .object_inits
                .iter()
                .find(|(name, _)| name == "<memory>.Point")
                .expect("Point load-time prototype emitted");
            assert_eq!(prototype_name, "<memory>.Point");
            let prototype = prototype.read().unwrap();
            assert_eq!(
                prototype.get_property("@"),
                Some(Value::String("<memory>.Point".to_string()))
            );
            assert_eq!(
                prototype
                    .properties
                    .get("@")
                    .map(|property| property.protection),
                Some(Protection::Readonly)
            );
            assert_eq!(prototype.get_property("x"), Some(Value::Nil));
            match prototype.get_property("describe") {
                Some(Value::Function(function)) => {
                    let function = function.read().unwrap();
                    assert_eq!(function.name, "<memory>.Point.describe");
                    assert!(function.instructions.is_empty());
                }
                other => panic!("expected origin method on prototype, got {other:?}"),
            }
            match prototype.get_property("to_string") {
                Some(Value::Function(function)) => {
                    let function = function.read().unwrap();
                    assert_eq!(function.name, "<memory>.Point.#ToString.to_string");
                    assert!(function.instructions.is_empty());
                }
                other => panic!("expected protocol method on prototype, got {other:?}"),
            }
        }

        let mut encoded = Vec::new();
        vmm::bytecode::serde::write_bytecode(&mut encoded, &bytecode)
            .expect("serialize struct bytecode");
        let bytecode = vmm::bytecode::serde::read_bytecode(&mut encoded.as_slice())
            .expect("deserialize struct bytecode");
        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        assert_eq!(
            vm.entrypoint_return(),
            Some(Value::String("Point prototype method 40".to_string()))
        );
    }

    #[test]
    fn test_type_names_as_values_load_type_prototypes() {
        let src = r#"
        struct Point:
            x: Int

        fn main():
            let point_type = Point
            let option_type = Option
            println(point_type)
            option_type
        "#;
        let bytecode = crate::compile(src).expect("program compiles");
        let main = bytecode
            .functions
            .iter()
            .find(|function| function.name == "main")
            .expect("main function emitted");
        let type_operands: Vec<_> = main
            .instructions
            .iter()
            .filter_map(|instruction| {
                (instruction.opcode == Opcode::LoadConst)
                    .then(|| instruction.operands.first())
                    .flatten()
                    .and_then(|operand| match operand {
                        OperandType::Property(name) => Some(name.as_str()),
                        _ => None,
                    })
            })
            .collect();
        assert!(type_operands.contains(&"<memory>.Point"));
        assert!(type_operands.contains(&"__ionvm.prelude.Option"));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        let Some(Value::Object(option_type)) = vm.entrypoint_return() else {
            panic!("expected Option prototype object");
        };
        let option_type = option_type.read().expect("Option prototype is readable");
        assert_eq!(
            option_type.get_property("@"),
            Some(Value::String("__ionvm.prelude.Option".to_string()))
        );
    }

    #[test]
    fn test_string_to_int_returns_result_enum_with_compiled_identity() {
        let bytecode = crate::compile(
            r#"
            fn main() -> Result[Int, String]:
                "invalid".to_int()
            "#,
        )
        .expect("program compiles");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        let Some(Value::Object(result)) = vm.entrypoint_return() else {
            panic!("expected Result enum");
        };
        let result = result.read().expect("Result object is readable");
        assert_eq!(
            result.get_property("@"),
            Some(Value::String("__ionvm.prelude.Result".to_string()))
        );
        assert_eq!(
            result.get_property("@@"),
            Some(Value::String("err".to_string()))
        );
        assert!(matches!(
            result.get_property("@payload_0"),
            Some(Value::String(_))
        ));
        assert!(result.prototype.is_some());

        let bytecode = crate::compile(
            r#"
            fn main() -> Result[Int, String]:
                "42".to_int()
            "#,
        )
        .expect("program compiles");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        let Some(Value::Object(result)) = vm.entrypoint_return() else {
            panic!("expected Result enum");
        };
        let result = result.read().expect("Result object is readable");
        assert_eq!(
            result.get_property("@@"),
            Some(Value::String("ok".to_string()))
        );
        assert_eq!(result.get_property("@payload_0"), Some(Value::Int(42)));
    }

    #[test]
    fn test_array_get_returns_result_enum_with_compiled_identity() {
        let run = |source: &str| {
            let bytecode = crate::compile(source).expect("program compiles");
            let mut vm = IonVM::new(bytecode).expect("initialize VM");
            vm.run().expect("run VM");
            let Some(Value::Object(result)) = vm.entrypoint_return() else {
                panic!("expected Result enum");
            };
            let result = result.read().expect("Result object is readable");
            assert_eq!(
                result.get_property("@"),
                Some(Value::String("__ionvm.prelude.Result".to_string()))
            );
            assert!(result.prototype.is_some());
            (result.get_property("@@"), result.get_property("@payload_0"))
        };
        assert_eq!(
            run("fn main() -> Result[Int, String]:\n    [10, 20].get(1)"),
            (Some(Value::String("ok".to_string())), Some(Value::Int(20)))
        );
        assert_eq!(
            run("fn main() -> Result[Int, String]:\n    [10, 20].get(2)"),
            (
                Some(Value::String("err".to_string())),
                Some(Value::String("index 2 is outside an array of length 2".to_string()))
            )
        );
    }

    #[test]
    fn test_array_pop_returns_some_or_none() {
        for (source, variant, payload) in [
            (
                "fn main() -> Option[Int]:\n    [7].pop()",
                "some",
                Some(Value::Int(7)),
            ),
            (
                "fn main() -> Option[Int]:\n    let values: Array[Int] = []\n    values.pop()",
                "none",
                None,
            ),
        ] {
            let bytecode = crate::compile(source).expect("program compiles");
            let mut vm = IonVM::new(bytecode).expect("initialize VM");
            vm.run().expect("run VM");
            let Some(Value::Object(option)) = vm.entrypoint_return() else {
                panic!("expected Option enum");
            };
            let option = option.read().expect("Option object is readable");
            assert_eq!(
                option.get_property("@@"),
                Some(Value::String(variant.to_string()))
            );
            assert_eq!(option.get_property("@payload_0"), payload);
            assert_eq!(
                option.get_property("@"),
                Some(Value::String("__ionvm.prelude.Option".to_string()))
            );
        }
    }

    #[test]
    fn test_json_get_returns_none_option_for_missing_path() {
        let bytecode = crate::compile(
            r#"
            fn main() -> Option[Int]:
                json_get("{\"value\": 1}", "missing")
            "#,
        )
        .expect("program compiles");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        let Some(Value::Object(option)) = vm.entrypoint_return() else {
            panic!("expected Option enum");
        };
        let option = option.read().expect("Option object is readable");
        assert_eq!(
            option.get_property("@"),
            Some(Value::String("__ionvm.prelude.Option".to_string()))
        );
        assert_eq!(
            option.get_property("@@"),
            Some(Value::String("none".to_string()))
        );
        assert!(option.prototype.is_some());
    }

    #[test]
    fn test_json_get_returns_some_option_for_present_path() {
        let bytecode = crate::compile(
            r#"
            fn main() -> Option[Int]:
                json_get("{\"value\": 42}", "value")
            "#,
        )
        .expect("program compiles");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        let Some(Value::Object(option)) = vm.entrypoint_return() else {
            panic!("expected Option enum");
        };
        let option = option.read().expect("Option object is readable");
        assert_eq!(
            option.get_property("@@"),
            Some(Value::String("some".to_string()))
        );
        assert_eq!(option.get_property("@payload_0"), Some(Value::Int(42)));
        assert!(option.prototype.is_some());
    }

    #[test]
    fn test_struct_constructor_pattern_destructures_fields() {
        let src = r#"
        struct Point:
            x: Int
            y: Int

        fn main() -> String:
            let point = Point(40, 2)
            return match point:
                Point(x, y) => "Point x=${x}, y=${y}"
                _ => "not a point"
        "#;
        let bytecode = crate::compile(src).expect("compile struct pattern");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        assert_eq!(
            vm.entrypoint_return(),
            Some(Value::String("Point x=40, y=2".to_string()))
        );
    }

    #[test]
    fn test_struct_pattern_matches_exact_compiled_name() {
        let src = r#"
        struct Point:
            x: Int
            y: Int

        struct Vec2:
            x: Int
            y: Int

        fn main() -> String:
            let point = Point(10, 20)
            return match point:
                Vec2(x, y) => "vec"
                Point(x, y) => "point"
                _ => "other"
        "#;
        let bytecode = crate::compile(src).expect("compile struct pattern");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        assert_eq!(
            vm.entrypoint_return(),
            Some(Value::String("point".to_string()))
        );
    }

    #[test]
    fn test_record_literal_and_field_access() {
        let src = r#"
        fn main() -> Int:
            let r = (x: 10, y: 20)
            return r.x + r.y
        "#;
        let bytecode = crate::compile(src).expect("compile record literal and access");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(30)));
    }

    #[test]
    fn test_record_shorthand_syntax() {
        let src = r#"
        fn main() -> Int:
            let x = 10
            let r = (x:, y: 20)
            return r.x + r.y
        "#;
        let bytecode = crate::compile(src).expect("compile record shorthand");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(30)));
    }

    #[test]
    fn test_record_pattern_matching() {
        let src = r#"
        fn main() -> Int:
            let r = (x: 10, y: 20)
            return match r:
                (x: a, y: b) => a + b
                _ => 0
        "#;
        let bytecode = crate::compile(src).expect("compile record pattern match");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(30)));
    }

    #[test]
    fn test_record_pattern_shorthand_and_structural_struct_match() {
        let src = r#"
        struct Point:
            x: Int
            y: Int

        fn main() -> Int:
            let p = Point(100, 200)
            return match p:
                (x:, y:) => x + y
                _ => 0
        "#;
        let bytecode = crate::compile(src).expect("compile structural record match on struct");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(300)));
    }

    #[test]
    fn test_struct_pattern_does_not_match_anonymous_record() {
        let src = r#"
        struct Point:
            x: Int
            y: Int

        fn main() -> String:
            let r = (x: 10, y: 20)
            return match r:
                Point(x, y) => "struct"
                (x:, y:) => "record"
                _ => "other"
        "#;
        let bytecode = crate::compile(src).expect("compile struct vs record match");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        assert_eq!(
            vm.entrypoint_return(),
            Some(Value::String("record".to_string()))
        );
    }

    #[test]
    fn test_tuple_pattern_vs_record_shorthand_pattern() {
        let src = r#"
        fn main() -> String:
            let pair = (1, 2)
            let result = match pair:
                (x, y) => "tuple: ${x}, ${y}"
                _ => "other"
            return result
        "#;
        let bytecode = crate::compile(src).expect("compile tuple pattern");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        assert_eq!(
            vm.entrypoint_return(),
            Some(Value::String("tuple: 1, 2".to_string()))
        );
    }

    #[test]
    fn test_named_struct_supports_both_positional_and_colon_shorthand() {
        let src = r#"
        struct Point:
            x: Int
            y: Int

        fn main() -> Int:
            let p1 = Point(10, 20)
            let sum1 = match p1:
                Point(x, y) => x + y
                _ => 0

            let p2 = Point(30, 40)
            let sum2 = match p2:
                Point(x:, y:) => x + y
                _ => 0

            return sum1 + sum2
        "#;
        let bytecode = crate::compile(src).expect("compile named struct pattern variants");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(100)));
    }

    #[test]
    fn test_primitive_format_method_uses_vm_formatter() {
        let src = r#"
        fn main() -> String:
            return 255.format("08x")
        "#;
        let bytecode = crate::compile(src).expect("compile primitive format call");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        assert_eq!(
            vm.entrypoint_return(),
            Some(Value::String("000000ff".to_string()))
        );
    }

    #[test]
    fn test_struct_to_string_protocol_method_is_bound_to_receiver() {
        let src = r#"
        struct Point:
            x: Int

        impl ToString for Point:
            fn to_string() -> String:
                return "Point x=${self.x}"

        fn main() -> String:
            let point = Point(42)
            return point.to_string()
        "#;
        let bytecode = crate::compile(src).expect("compile ToString implementation");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        assert_eq!(
            vm.entrypoint_return(),
            Some(Value::String("Point x=42".to_string()))
        );
    }

    #[test]
    fn test_string_return_value_is_copied() {
        let src = r#"
        fn message() -> String: {
            return "hello";
        }

        fn main() -> String: {
            return message();
        }
        "#;
        let bytecode = crate::compile(src).expect("compile string-returning function");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        assert_eq!(
            vm.entrypoint_return(),
            Some(Value::String("hello".to_string()))
        );
    }

    #[test]
    fn test_struct_constructor_validates_field_count_and_types() {
        let missing_field = r#"
        struct Point: { x: Int }
        fn main() -> Int: {
            let point = Point();
            return 0;
        }
        "#;
        assert!(crate::compile(missing_field).is_err());

        let wrong_field_type = r#"
        struct Point: { x: Int }
        fn main() -> Int: {
            let point = Point("not an int");
            return 0;
        }
        "#;
        assert!(crate::compile(wrong_field_type).is_err());
    }

    #[test]
    fn test_codegen_and_run_simple_add() {
        let src = r#"
        fn main() -> Int: {
            let a = 40;
            let b = 2;
            return a + b;
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let bytecode = CodeEmitter::emit_program(&ssa);
        let mut out = Vec::new();
        let _ = vmm::bytecode::disasm::print_disassembly(&mut out, &bytecode);
        println!("{}", String::from_utf8_lossy(&out));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(42)));
    }

    #[test]
    fn test_codegen_and_run_function_returning_closure() {
        let src = r#"
        fn make_multiplier(factor: Int) -> fn(Int) -> Int: {
            return fn(x: Int) -> Int: {
                return x * factor;
            };
        }

        fn main() -> Int: {
            let double = make_multiplier(2);
            let triple = make_multiplier(3);
            let r1 = double(10);
            let r2 = triple(10);
            return r1 + r2;
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let bytecode = CodeEmitter::emit_program(&ssa);

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(50)));
    }

    #[test]
    fn test_codegen_and_run_closure_capturing_value() {
        let src = r#"
        fn main() -> Int: {
            let x = 40;
            let add_x = fn(y: Int) -> Int: {
                return x + y;
            };
            return add_x(2);
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let bytecode = CodeEmitter::emit_program(&ssa);
        let mut out = Vec::new();
        let _ = vmm::bytecode::disasm::print_disassembly(&mut out, &bytecode);
        println!("{}", String::from_utf8_lossy(&out));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(42)));
    }

    #[test]
    fn test_codegen_and_run_mixed_array() {
        let src = r#"
        fn main() -> Float: {
            let a = [1, 2, 3.0, 4];
            return a[2];
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = crate::TypeInferrer::new();
        inferrer.register_module_declarations(&module);
        let type_maps = inferrer.infer_program(&ssa).expect("types inferred");
        let bytecode = CodeEmitter::emit_program_with_types(&ssa, Some(&type_maps));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        assert_eq!(vm.entrypoint_return(), Some(Value::Float(3.0)));
    }

    #[test]
    fn test_codegen_and_run_const_statements() {
        let src = r#"
        const G = 100;
        fn main() -> Int: {
            const a = 42;
            return G + a;
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = crate::TypeInferrer::new();
        inferrer.register_module_declarations(&module);
        let type_maps = inferrer.infer_program(&ssa).expect("types inferred");
        let bytecode = CodeEmitter::emit_program_with_types(&ssa, Some(&type_maps));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(142)));
    }

    #[test]
    fn test_codegen_and_run_simd_float_array_vector_add() {
        let src = r#"
        fn main(): {
            let a = [1.0, 2.0, 3.0, 4.0];
            let b = [10.0, 20.0, 30.0, 40.0];
            let c = a + b;
            return c;
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = crate::TypeInferrer::new();
        inferrer.register_module_declarations(&module);
        let type_maps = inferrer.infer_program(&ssa).expect("types inferred");
        let bytecode = CodeEmitter::emit_program_with_types(&ssa, Some(&type_maps));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        if let Some(Value::FloatArray(arr)) = vm.entrypoint_return() {
            let r = arr.read().unwrap();
            assert_eq!(&*r, &[11.0, 22.0, 33.0, 44.0]);
        } else {
            panic!(
                "Expected FloatArray return, got {:?}",
                vm.entrypoint_return()
            );
        }
    }

    #[test]
    fn test_codegen_and_run_simd_loop_auto_vectorization() {
        let src = r#"
        fn main(): {
            let limit = 10;
            let arr = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            let i = 0;
            while i < limit: {
                arr[i] = i * 2;
                i = i + 1;
            };
            return arr[4];
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = crate::TypeInferrer::new();
        inferrer.register_module_declarations(&module);
        let type_maps = inferrer.infer_program(&ssa).expect("types inferred");
        let bytecode = CodeEmitter::emit_program_with_types(&ssa, Some(&type_maps));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(8)));
    }

    #[test]
    fn test_codegen_and_run_indented_function_syntax() {
        let src = r#"
        fn main():
            const a = 42
            let b = a * 3
            return b - a
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = crate::TypeInferrer::new();
        inferrer.register_module_declarations(&module);
        let type_maps = inferrer.infer_program(&ssa).expect("types inferred");
        let bytecode = CodeEmitter::emit_program_with_types(&ssa, Some(&type_maps));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(84)));
    }

    #[test]
    fn test_codegen_and_run_indented_closures_in_array() {
        let src = r#"
        fn main():
            let funcs = [
                fn(x: Int) -> Int:
                    let y = x + 10
                    return y,
                fn(x: Int) -> Int:
                    let z = x * 3
                    return z,
            ]
            let f0 = funcs[0]
            let f1 = funcs[1]
            return f0(5) + f1(5)
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = crate::TypeInferrer::new();
        inferrer.register_module_declarations(&module);
        let type_maps = inferrer.infer_program(&ssa).expect("types inferred");
        let bytecode = CodeEmitter::emit_program_with_types(&ssa, Some(&type_maps));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(30)));
    }

    #[test]
    fn test_codegen_and_run_implicit_tail_returns() {
        let src = r#"
        fn make_counter(start: Int):
            let x = start
            fn() -> Int:
                x = x + 1
                x

        fn main() -> Int:
            let counter = make_counter(19)
            counter()
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = crate::TypeInferrer::new();
        inferrer.register_module_declarations(&module);
        let type_maps = inferrer.infer_program(&ssa).expect("types inferred");
        let bytecode = CodeEmitter::emit_program_with_types(&ssa, Some(&type_maps));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(20)));
    }

    #[test]
    fn test_codegen_and_run_nested_returned_closure() {
        let src = r#"
        fn main() -> Float:
            let make_multiplier = fn(factor: Float):
                fn(value: Float) -> Float:
                    value * factor
            let multiply = make_multiplier(2.2)
            multiply(10.1)
        "#;
        let bytecode = crate::compile(src).expect("program compiles");
        let inner_lambda = bytecode
            .functions
            .iter()
            .find(|function| {
                function.instructions.iter().any(|instruction| {
                    instruction
                        .operands
                        .iter()
                        .any(|operand| matches!(operand, OperandType::Captured(0)))
                })
            })
            .expect("nested lambda exists");
        assert!(
            inner_lambda
                .instructions
                .iter()
                .any(|instruction| instruction.opcode == Opcode::FMulRRR)
        );
        let outer_lambda = bytecode
            .functions
            .iter()
            .find(|function| {
                function
                    .instructions
                    .iter()
                    .any(|instruction| instruction.opcode == Opcode::MakeClosure)
            })
            .expect("outer lambda creates a closure");

        assert!(
            outer_lambda
                .instructions
                .iter()
                .any(|instruction| { instruction.opcode == Opcode::MakeClosure })
        );
        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        let Some(Value::Float(result)) = vm.entrypoint_return() else {
            panic!("expected floating-point result");
        };
        assert!((result - 22.22).abs() < 1e-12);
    }

    #[test]
    fn test_codegen_and_run_tagged_enum_constructors_and_match() {
        let src = r#"
        enum Shape:
            Circle(Float)
            Rect(Float, Float)
            Point

        fn area(shape: Shape) -> Result[Float, String]:
            match shape:
                :Circle(radius) => :ok(radius * radius)
                :Rect(width, height) => :ok(width * height)
                _ => :err("unsupported")

        fn main() -> Result[Float, String]:
            area(:Circle(3.5))
        "#;
        let bytecode = crate::compile(src).expect("program compiles");
        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        let Some(Value::Object(result)) = vm.entrypoint_return() else {
            panic!("expected enum object");
        };
        let result = result.read().expect("enum object is readable");
        assert_eq!(
            result.get_property("@"),
            Some(Value::String("__ionvm.prelude.Result".to_string()))
        );
        assert_eq!(
            result
                .properties
                .get("@")
                .map(|property| property.protection),
            Some(Protection::Readonly)
        );
        assert_eq!(
            result.get_property("@@"),
            Some(Value::String("ok".to_string()))
        );
        assert_eq!(
            result
                .properties
                .get("@@")
                .map(|property| property.protection),
            Some(Protection::Readonly)
        );
        assert_eq!(result.get_property("@payload_0"), Some(Value::Float(12.25)));
    }

    #[test]
    fn test_enum_methods_are_registered_in_load_time_prototype() {
        let src = r#"
        enum Shape:
            Circle(Float)

        impl ToString for Shape:
            fn to_string() -> String:
                return match self:
                    :Circle(radius) => "Circle(radius=${radius})"

        fn main() -> String:
            return :Circle(3.5).to_string()
        "#;
        let bytecode = crate::compile(src).expect("program compiles");
        let (_, prototype) = bytecode
            .object_inits
            .iter()
            .find(|(name, _)| name == "<memory>.Shape")
            .expect("Shape load-time prototype emitted");
        {
            let prototype = prototype.read().unwrap();
            assert_eq!(
                prototype.get_property("@"),
                Some(Value::String("<memory>.Shape".to_string()))
            );
            assert_eq!(
                prototype
                    .properties
                    .get("@")
                    .map(|property| property.protection),
                Some(Protection::Readonly)
            );
            assert_eq!(prototype.get_property("@@"), None);
        }
        match prototype.read().unwrap().get_property("to_string") {
            Some(Value::Function(function)) => {
                assert_eq!(
                    function.read().unwrap().name,
                    "<memory>.Shape.#ToString.to_string"
                );
            }
            other => panic!("expected enum ToString method in prototype, got {other:?}"),
        }

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        assert_eq!(
            vm.entrypoint_return(),
            Some(Value::String("Circle(radius=3.5)".to_string()))
        );
    }

    #[test]
    fn test_prelude_result_generic_methods() {
        let src = r#"
        fn increment(value: Int) -> Int:
            return value + 1

        fn chain(value: Int) -> Result[Int, String]:
            return :ok(value + 1)

        fn suffix(message: String) -> String:
            return message + "!"

        fn recover(message: String) -> Result[Int, String]:
            return :ok(42)

        fn main() -> Result[Int, String]:
            let mapped = :ok(20).map(increment)
            let mapped_text = :ok("value").map(suffix)
            let chained = mapped.and_then(chain)
            let mapped_error = :err("bad").map_err(suffix)
            let recovered = mapped_error.or_else(recover)
            let success_status = chained.is_ok()
            let error_status = mapped_error.is_err()
            let fallback = :err("missing").unwrap_or(24)
            recovered
        "#;
        let bytecode = crate::compile(src).expect("program compiles");
        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        let Some(Value::Object(result)) = vm.entrypoint_return() else {
            panic!("expected Result enum object");
        };
        let result = result.read().expect("Result object is readable");
        assert_eq!(
            result.get_property("@"),
            Some(Value::String("__ionvm.prelude.Result".to_string()))
        );
        assert_eq!(
            result.get_property("@@"),
            Some(Value::String("ok".to_string()))
        );
        assert_eq!(result.get_property("@payload_0"), Some(Value::Int(42)));
    }

    #[test]
    fn test_prelude_option_generic_methods() {
        let src = r#"
        fn increment(value: Int) -> Int:
            return value + 1

        fn to_option(value: Int) -> Option[Int]:
            return :some(value + 1)

        fn fallback() -> Option[Int]:
            return :some(40)

        fn main() -> Option[Int]:
            let mapped = :some(20).map(increment)
            let chained = mapped.and_then(to_option)
            let absent = :none
            let is_absent = absent.is_none()
            let is_present = chained.is_some()
            let value = :none.unwrap_or(7)
            let recovered = absent.or_else(fallback)
            recovered
        "#;
        let bytecode = crate::compile(src).expect("program compiles");
        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        let Some(Value::Object(option)) = vm.entrypoint_return() else {
            panic!("expected Option enum object");
        };
        let option = option.read().expect("Option object is readable");
        assert_eq!(
            option.get_property("@"),
            Some(Value::String("__ionvm.prelude.Option".to_string()))
        );
        assert_eq!(
            option.get_property("@@"),
            Some(Value::String("some".to_string()))
        );
        assert_eq!(option.get_property("@payload_0"), Some(Value::Int(40)));
    }

    #[test]
    fn test_codegen_shared_closure_environment_mutation() {
        let src = r#"
        fn make_closures(x: Int):
            let m = x
            return [
                fn(y: Int):
                    return m + y,
                fn(y: Int):
                    m = m + y
                    return m
            ]

        fn main() -> Int:
            let closures = make_closures(5)
            let a = closures[0](2)
            let b = closures[1](2)
            let c = closures[0](2)
            return a + b + c
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = crate::TypeInferrer::new();
        inferrer.register_module_declarations(&module);
        let type_maps = inferrer.infer_program(&ssa).expect("types inferred");
        let bytecode = CodeEmitter::emit_program_with_types(&ssa, Some(&type_maps));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        // a = 7, b = 7, c = 9 => 7 + 7 + 9 = 23
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(23)));
    }

    #[test]
    fn test_codegen_and_run_actor_spawn_send_receive() {
        let src = r#"
        fn worker(main_pid: Int):
            let msg = receive()
            send(main_pid, msg * 2)

        fn main() -> Int:
            let worker_pid = spawn worker(0)
            send(worker_pid, 21)
            let reply = receive()
            return reply
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = crate::TypeInferrer::new();
        inferrer.register_module_declarations(&module);
        let type_maps = inferrer.infer_program(&ssa).expect("types inferred");
        let bytecode = CodeEmitter::emit_program_with_types(&ssa, Some(&type_maps));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        assert_eq!(vm.entrypoint_return(), Some(Value::Int(42)));
    }

    #[test]
    fn test_codegen_and_run_string_and_json_builtins() {
        let src = r#"
        fn main() -> String:
            let s = "  hello:world:mesh  "
            let trimmed = str_trim(s)
            let parts = str_split(trimmed, ":")
            let joined = str_replace(trimmed, ":", " ")
            return joined
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = crate::TypeInferrer::new();
        inferrer.register_module_declarations(&module);
        let type_maps = inferrer.infer_program(&ssa).expect("types inferred");
        let bytecode = CodeEmitter::emit_program_with_types(&ssa, Some(&type_maps));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        assert_eq!(
            vm.entrypoint_return(),
            Some(Value::String("hello world mesh".to_string()))
        );
    }

    #[test]
    fn test_codegen_and_run_json_stringify() {
        let src = r#"
        fn main() -> String:
            let payload = json_parse("{\"name\":\"mesh\",\"version\":\"0.1.0\"}")
            let s = json_stringify(payload)
            return s
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = crate::TypeInferrer::new();
        inferrer.register_module_declarations(&module);
        let type_maps = inferrer.infer_program(&ssa).expect("types inferred");
        let bytecode = CodeEmitter::emit_program_with_types(&ssa, Some(&type_maps));

        let mut vm = IonVM::new(bytecode).expect("init vm");
        vm.run().expect("run vm");
        let ret = vm.entrypoint_return().unwrap();
        match ret {
            Value::String(s) => {
                assert!(s.contains("\"name\":\"mesh\""));
                assert!(s.contains("\"version\":\"0.1.0\""));
            }
            _ => panic!("Expected String"),
        }
    }

    fn run_main(src: &str) -> Option<Value> {
        let bytecode = crate::compile(src).expect("compile");
        let mut vm = IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        vm.entrypoint_return()
    }

    #[test]
    fn test_while_keeps_assignment_made_before_break() {
        let src = r#"
        fn main() -> Int:
            let i = 0
            let found = 0
            while i < 10:
                if i == 5:
                    found = 42
                    break
                i = i + 1
            return found * 100 + i
        "#;
        assert_eq!(run_main(src), Some(Value::Int(4205)));
    }

    #[test]
    fn test_while_merges_normal_exit_with_break() {
        let src = r#"
        fn main() -> Int:
            let i = 0
            let found = 7
            while i < 3:
                if i == 5:
                    found = 42
                    break
                i = i + 1
            return found * 100 + i
        "#;
        assert_eq!(run_main(src), Some(Value::Int(703)));
    }

    #[test]
    fn test_loop_updates_variables_and_exits_on_break() {
        let src = r#"
        fn main() -> Int:
            let i = 0
            let sum = 0
            loop:
                i = i + 1
                if i == 5:
                    break
                sum = sum + i
            return sum * 100 + i
        "#;
        assert_eq!(run_main(src), Some(Value::Int(1005)));
    }

    #[test]
    fn test_continue_keeps_assignments() {
        let src = r#"
        fn main() -> Int:
            let i = 0
            let sum = 0
            while i < 10:
                i = i + 1
                if i == 5:
                    continue
                sum = sum + i
            return sum
        "#;
        assert_eq!(run_main(src), Some(Value::Int(50)));
    }

    #[test]
    fn test_break_and_continue_target_the_inner_loop() {
        let src = r#"
        fn main() -> Int:
            let i = 0
            let sum = 0
            while i < 3:
                i = i + 1
                let j = 0
                loop:
                    j = j + 1
                    if j == 2:
                        continue
                    if j > 3:
                        break
                    sum = sum + j
            return sum
        "#;
        assert_eq!(run_main(src), Some(Value::Int(12)));
    }

    #[test]
    fn test_loop_sees_assignment_nested_in_let_initializer() {
        let src = r#"
        fn main() -> Int:
            let i = 0
            while i < 3:
                let seen = match i:
                    0 => { i = i + 1 }
                    _ => { i = i + 2 }
            return i
        "#;
        assert_eq!(run_main(src), Some(Value::Int(3)));
    }

    #[test]
    fn test_while_condition_containing_a_branch() {
        let src = r#"
        fn main() -> Int:
            let i = 0
            while (if i < 5: { true } else: { false }):
                i = i + 1
            return i
        "#;
        assert_eq!(run_main(src), Some(Value::Int(5)));
    }

    #[test]
    fn test_match_arm_assignment_is_visible_after_match() {
        let src = r#"
        fn main() -> Int:
            let x = 1
            match 3:
                3 => { x = 7 }
                _ => { x = 9 }
            return x
        "#;
        assert_eq!(run_main(src), Some(Value::Int(7)));
    }

    #[test]
    fn test_match_without_a_matching_arm_keeps_variables() {
        let src = r#"
        fn main() -> Int:
            let x = 1
            match 3:
                4 => { x = 7 }
                5 => { x = 9 }
            return x
        "#;
        assert_eq!(run_main(src), Some(Value::Int(1)));
    }

    #[test]
    fn test_break_from_match_arm() {
        let src = r#"
        fn main() -> Int:
            let i = 0
            let last = 0
            while i < 10:
                i = i + 1
                match i:
                    4 => { break }
                    2 => { continue }
                    _ => { last = i }
            return last * 100 + i
        "#;
        assert_eq!(run_main(src), Some(Value::Int(304)));
    }

    #[test]
    fn test_inner_let_does_not_overwrite_outer_variable() {
        let src = r#"
        fn main() -> Int:
            let x = 1
            let y = 0
            if x == 1:
                let x = 50
                y = x
            return y * 10 + x
        "#;
        assert_eq!(run_main(src), Some(Value::Int(501)));
    }

    #[test]
    fn test_match_binding_does_not_overwrite_outer_variable() {
        let src = r#"
        fn main() -> Int:
            let x = 1
            let y = match 5:
                x => x + 1
            return y * 10 + x
        "#;
        assert_eq!(run_main(src), Some(Value::Int(61)));
    }

    #[test]
    fn test_variables_can_be_swapped_in_a_loop() {
        let src = r#"
        fn main() -> Int:
            let a = 1
            let b = 2
            let i = 0
            while i < 3:
                let t = a
                a = b
                b = t
                i = i + 1
            return a * 10 + b
        "#;
        assert_eq!(run_main(src), Some(Value::Int(21)));
    }

    #[test]
    fn test_loop_latch_does_not_read_overwritten_register() {
        let src = r#"
        fn main() -> Int:
            let a = 0
            let b = 1
            let i = 0
            while i < 10:
                i = i + 1
                let t = a + b
                a = b
                b = t
            return a
        "#;
        assert_eq!(run_main(src), Some(Value::Int(55)));
    }

    #[test]
    fn test_loop_latch_result_used_by_two_variables() {
        let src = r#"
        fn main() -> Int:
            let last = 0
            let i = 0
            while i < 10:
                let x = i + 1
                last = x
                i = x
            return last * 100 + i
        "#;
        assert_eq!(run_main(src), Some(Value::Int(1010)));
    }

    #[test]
    fn test_value_computed_before_loop_survives_the_loop() {
        let src = r#"
        fn three() -> Int:
            return 3

        fn main() -> Int:
            let i = 0
            let start = three() + 1
            let current = start
            while i < 3:
                i = i + 1
                current = current + 1
            return start * 10 + current
        "#;
        assert_eq!(run_main(src), Some(Value::Int(47)));
    }

    #[test]
    fn test_closure_created_after_a_skipped_branch() {
        let src = r#"
        fn pick(flag: Bool, x: Int) -> Int:
            let r = 0
            if flag:
                let f = fn():
                    return x + 1
                r = f()
            let g = fn():
                return x + 2
            return r + g()

        fn main() -> Int:
            return pick(true, 10) * 100 + pick(false, 10)
        "#;
        assert_eq!(run_main(src), Some(Value::Int(2312)));
    }

    #[test]
    fn test_captured_variable_assigned_in_a_branch() {
        let src = r#"
        fn counter(start: Int) -> fn(Bool) -> Int:
            let c = start
            return fn(add: Bool) -> Int:
                if add:
                    c = c + 1
                return c

        fn main() -> Int:
            let next = counter(5)
            let a = next(false)
            let b = next(true)
            return a * 10 + b
        "#;
        assert_eq!(run_main(src), Some(Value::Int(56)));
    }
}
