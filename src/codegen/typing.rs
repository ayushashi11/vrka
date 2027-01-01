//! Works out the types that go into the bytecode file, and makes the code pass IonVM's load-time
//! checker.
//!
//! The emitter's code rests on inferred types, and inference can be wrong. So nothing here takes an
//! inferred type as proof. It is a hint: it says which type to try. This pass follows the values
//! through the whole program and keeps only what holds. Where a value can't be proved to have the
//! type that an instruction needs, it puts a `cast` in front, which checks the value at run time,
//! or it uses the general form of the instruction, which takes anything.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use vmm::bytecode::instruction::{Bytecode, Instruction, OperandType};
use vmm::bytecode::opcode::Opcode;
use vmm::bytecode::types::{FnSig, FnTypes, Layout, LayoutKind, Ty};
use vmm::bytecode::verify::{self, Callee, Program, Step, constant_type, read_before_written, step};
use vmm::lang::types::{Function, FunctionType, Value};

/// What the compiler believes about a function before anything is proved.
#[derive(Debug, Clone, Default)]
pub struct Hints {
    pub params: Vec<Option<Ty>>,
    pub ret: Option<Ty>,
    /// Types of registers, where inference found a number, a bool or text.
    pub registers: HashMap<usize, Ty>,
}

/// Give `bytecode` types: the layouts of its structs and enums, and the types of its functions.
/// `hints` has one entry for each function, by name. `layouts` holds the annotated types.
pub fn add_types(bytecode: &mut Bytecode, layouts: Vec<Layout>, hints: &HashMap<String, Hints>) {
    let mut typer = Typer::new(bytecode, layouts, hints);
    loop {
        typer.find_types(&bytecode.functions);
        let mut finished = true;
        for (index, function) in bytecode.functions.iter().enumerate() {
            finished &= !is_code(function) || typer.widen_unwritten(index, function);
        }
        if finished {
            break;
        }
    }
    for (index, function) in bytecode.functions.iter_mut().enumerate() {
        if is_code(function) {
            typer.rewrite(index, function);
        }
    }
    bytecode.layouts = Some(typer.program.layouts);
}

fn is_code(function: &Function) -> bool {
    matches!(function.fn_type, FunctionType::Regular | FunctionType::Closure)
}

fn is_primitive(ty: &Ty) -> bool {
    matches!(ty, Ty::Int | Ty::Float | Ty::Bool | Ty::Text)
}

/// Can a slot of type `want` stay that way when a value of type `have` goes into it?
///
/// An `any` gets a cast on the way in. Not for arrays: an array that inference calls `[int]` can be
/// a general array when the program runs, and code that works on either must keep working.
fn accepts(want: &Ty, have: &Ty) -> bool {
    let castable = is_primitive(want) || matches!(want, Ty::Named(_));
    have.flows_to(want) || (*have == Ty::Any && castable)
}

/// The type for a register that holds both.
fn join(a: &Ty, b: &Ty) -> Ty {
    if a == b { a.clone() } else { Ty::Any }
}

struct FunctionState {
    name: String,
    /// Registers not known yet are `Any` here.
    types: FnTypes,
    known: Vec<bool>,
    /// An `any` register for values on their way somewhere else. It comes after the emitter's.
    spare: usize,
    /// Registers that some path reads before it writes them. They must be `any`, which starts as nil.
    unwritten: HashSet<usize>,
    hints: HashMap<usize, Ty>,
    ret_known: bool,
    ret_declared: bool,
}

struct Typer {
    program: Program,
    functions: Vec<FunctionState>,
    index: HashMap<String, usize>,
    /// Has a parameter, result, field or payload type changed in this round?
    signatures_changed: bool,
}

/// Somewhere a value goes that has one type for the whole program.
enum Slot {
    Param(usize, usize),
    Field(u32, usize),
    Payload(u32, usize, usize),
    Ret,
}

impl Typer {
    fn new(bytecode: &Bytecode, layouts: Vec<Layout>, hints: &HashMap<String, Hints>) -> Self {
        let mut program = Program {
            type_objects: bytecode.object_inits.iter().map(|(name, _)| name.clone()).collect(),
            ..Program::default()
        };

        // A function that uses `self` needs an object of the type it is a method of.
        let mut owners: HashMap<String, Vec<u32>> = HashMap::new();
        for (name, object) in &bytecode.object_inits {
            let Some(layout) = layouts.iter().find(|layout| layout.name == *name) else {
                continue;
            };
            for property in object.read().unwrap().properties.values() {
                if let Value::Function(method) = &property.value {
                    owners.entry(method.read().unwrap().name.clone()).or_default().push(layout.id);
                }
            }
        }
        program.layouts = layouts.into_iter().map(Arc::new).collect();

        let mut functions = Vec::new();
        let mut index = HashMap::new();
        for function in &bytecode.functions {
            let hints = hints.get(&function.name).cloned().unwrap_or_default();
            let uses_this = function
                .instructions
                .iter()
                .any(|inst| inst.operands.contains(&OperandType::This));
            let this = match owners.get(&function.name).map(Vec::as_slice) {
                Some([owner]) if uses_this => Ty::Named(*owner),
                _ => Ty::Any,
            };
            // The VM starts `main` without arguments, so they are all nil.
            let params = (0..function.argument_count)
                .map(|i| match hints.params.get(i) {
                    Some(Some(ty)) if function.name != "main" => ty.clone(),
                    _ => Ty::Any,
                })
                .collect();
            let spare = function.register_count;
            index.insert(function.name.clone(), functions.len());
            functions.push(FunctionState {
                name: function.name.clone(),
                types: FnTypes {
                    params,
                    ret: hints.ret.clone().unwrap_or(Ty::Any),
                    this,
                    registers: vec![Ty::Any; spare + 1],
                },
                known: vec![false; spare + 1],
                spare,
                unwritten: HashSet::new(),
                hints: hints.registers,
                ret_known: hints.ret.is_some(),
                ret_declared: hints.ret.is_some(),
            });
            program.functions.insert(function.name.clone(), Callee { types: None });
        }
        let mut typer = Typer { program, functions, index, signatures_changed: false };
        for (i, function) in bytecode.functions.iter().enumerate() {
            if is_code(function) {
                typer.publish(i);
            }
        }
        typer
    }

    /// Let callers see the current parameter and result types of a function.
    fn publish(&mut self, f: usize) {
        let state = &self.functions[f];
        let types = FnTypes { registers: vec![], ..state.types.clone() };
        let callee = Callee { types: Some(Arc::new(types)) };
        self.program.functions.insert(state.name.clone(), callee);
        self.signatures_changed = true;
    }

    /// Follow the values through every function until nothing changes. Types only ever move towards
    /// `any`, so this ends.
    fn find_types(&mut self, functions: &[Function]) {
        loop {
            self.signatures_changed = false;
            for state in &mut self.functions {
                for register in 0..state.known.len() {
                    let is_any = register == state.spare || state.unwritten.contains(&register);
                    state.known[register] = is_any;
                    state.types.registers[register] = Ty::Any;
                }
            }
            let mut changed = true;
            while changed {
                changed = false;
                for (f, function) in functions.iter().enumerate() {
                    if is_code(function) {
                        for inst in &function.instructions {
                            changed |= self.follow(f, function, inst);
                        }
                    }
                }
            }
            if !self.signatures_changed {
                return;
            }
        }
    }

    /// Apply one instruction to what is known. Returns whether that changed anything.
    fn follow(&mut self, f: usize, function: &Function, inst: &Instruction) -> bool {
        let mut changed = false;
        for inst in self.select(f, inst) {
            changed |= self.widen_slots(f, &inst);
            if self.waits_for_result(&inst) {
                return changed;
            }
            let Ok(step) = self.step(f, function, &inst) else {
                return changed;
            };
            if step.uses.iter().any(|read| !self.functions[f].known[read.register]) {
                return changed;
            }
            let state = &mut self.functions[f];
            let jumps = step.jumps.iter().flat_map(|jump| &jump.writes);
            for (register, ty) in step.writes.iter().chain(jumps) {
                let new = if state.known[*register] {
                    join(&state.types.registers[*register], ty)
                } else {
                    ty.clone()
                };
                if !state.known[*register] || state.types.registers[*register] != new {
                    state.known[*register] = true;
                    state.types.registers[*register] = new;
                    changed = true;
                }
            }
        }
        changed
    }

    fn step(&self, f: usize, function: &Function, inst: &Instruction) -> Result<Step, String> {
        let is_closure = function.fn_type == FunctionType::Closure;
        step(&self.program, &self.functions[f].types, is_closure, inst)
    }

    /// Does this instruction name a function whose result type isn't known yet?
    fn waits_for_result(&self, inst: &Instruction) -> bool {
        inst.opcode != Opcode::Spawn
            && inst.operands.iter().any(|operand| match operand {
                OperandType::Function(name) => self.index.get(name).is_some_and(|&callee| {
                    !self.functions[callee].ret_known
                        && self.program.functions[name].types.is_some()
                }),
                _ => false,
            })
    }

    /// The type of a value operand, if it is known.
    fn operand_type(&self, f: usize, operand: &OperandType) -> Option<Ty> {
        let state = &self.functions[f];
        match operand {
            OperandType::Register(register) => {
                state.known[*register].then(|| state.types.registers[*register].clone())
            }
            OperandType::Constant(value) => constant_type(value).ok(),
            OperandType::Argument(i) => state.types.params.get(*i).cloned(),
            OperandType::This => Some(state.types.this.clone()),
            OperandType::SelfProc => Some(Ty::Int),
            _ => Some(Ty::Any),
        }
    }

    /// Widen the parameters, fields, payloads and results that this instruction puts something
    /// else into.
    fn widen_slots(&mut self, f: usize, inst: &Instruction) -> bool {
        let mut values: Vec<(Slot, OperandType)> = Vec::new();
        let operands = &inst.operands;
        let list = |i: usize| match &operands[i] {
            OperandType::RegisterList(registers) => {
                registers.iter().map(|r| OperandType::Register(*r)).collect()
            }
            _ => Vec::new(),
        };
        match (inst.opcode, &operands[..]) {
            (Opcode::Call | Opcode::Spawn, [OperandType::Function(name), _, args @ .., _]) => {
                let callee = self.index.get(name).copied();
                for (i, arg) in args.iter().enumerate() {
                    if let Some(callee) = callee {
                        values.push((Slot::Param(callee, i), arg.clone()));
                    }
                }
            }
            (Opcode::NewStruct, [OperandType::Property(name), ..]) => {
                if let Some(layout) = self.program.layout(name) {
                    for (i, value) in list(1).into_iter().enumerate() {
                        values.push((Slot::Field(layout.id, i), value));
                    }
                }
            }
            (Opcode::EMakeEnum, [name, variant, ..]) => {
                if let Some((layout, variant)) = self.find_variant(name, variant) {
                    for (i, value) in list(2).into_iter().enumerate() {
                        values.push((Slot::Payload(layout, variant, i), value));
                    }
                }
            }
            (Opcode::SetProp, [object, OperandType::Property(name), value]) => {
                if let Some(Ty::Named(id)) = self.operand_type(f, object) {
                    if let LayoutKind::Struct(fields) = &self.program.layouts[id as usize].kind {
                        if let Some(i) = fields.iter().position(|(field, _)| field == name) {
                            values.push((Slot::Field(id, i), value.clone()));
                        }
                    }
                }
            }
            (Opcode::Ret, [value]) => values.push((Slot::Ret, value.clone())),
            _ => {}
        }
        let mut changed = false;
        for (slot, value) in values {
            if let Some(have) = self.operand_type(f, &value) {
                changed |= self.widen(f, slot, &have);
            }
        }
        changed
    }

    fn find_variant(&self, name: &OperandType, variant: &OperandType) -> Option<(u32, usize)> {
        let (OperandType::Constant(Value::String(name)), OperandType::Constant(Value::String(variant))) =
            (name, variant)
        else {
            return None;
        };
        let layout = self.program.layout(name)?;
        let LayoutKind::Enum(variants) = &layout.kind else {
            return None;
        };
        Some((layout.id, variants.iter().position(|(name, _)| name == variant)?))
    }

    fn widen(&mut self, f: usize, slot: Slot, have: &Ty) -> bool {
        match slot {
            Slot::Param(callee, i) => {
                let state = &mut self.functions[callee];
                let Some(want) = state.types.params.get_mut(i) else {
                    return false;
                };
                if accepts(want, have) {
                    return false;
                }
                *want = Ty::Any;
                if *have != Ty::Any {
                    // Inference got this function wrong, so don't trust the rest of what it said.
                    state.hints.clear();
                }
                self.publish(callee);
            }
            Slot::Ret => {
                let state = &mut self.functions[f];
                let new = if !state.ret_known {
                    have.clone()
                } else if !state.ret_declared {
                    join(&state.types.ret, have)
                } else if accepts(&state.types.ret, have) {
                    return false;
                } else {
                    Ty::Any
                };
                if state.ret_known && state.types.ret == new {
                    return false;
                }
                state.ret_known = true;
                state.types.ret = new;
                self.publish(f);
            }
            Slot::Field(id, i) => {
                let layout = Arc::make_mut(&mut self.program.layouts[id as usize]);
                let LayoutKind::Struct(fields) = &mut layout.kind else {
                    return false;
                };
                match fields.get_mut(i) {
                    Some((_, want)) if !accepts(want, have) => *want = Ty::Any,
                    _ => return false,
                }
                self.signatures_changed = true;
            }
            Slot::Payload(id, variant, i) => {
                let layout = Arc::make_mut(&mut self.program.layouts[id as usize]);
                let LayoutKind::Enum(variants) = &mut layout.kind else {
                    return false;
                };
                match variants[variant].1.get_mut(i) {
                    Some(want) if !accepts(want, have) => *want = Ty::Any,
                    _ => return false,
                }
                self.signatures_changed = true;
            }
        }
        true
    }

    /// Choose the instructions that do the work of `inst`, given what is known about its operands.
    fn select(&self, f: usize, inst: &Instruction) -> Vec<Instruction> {
        let state = &self.functions[f];
        let operands = &inst.operands;
        let one = |opcode: Opcode| vec![Instruction::new(opcode, operands.clone())];
        let ty = |i: usize| self.operand_type(f, &operands[i]);
        // Has this operand the type, or does inference say so, so that a cast is worth a try?
        let fits = |i: usize, want: Ty| match ty(i) {
            None => true,
            Some(Ty::Any) => match &operands[i] {
                OperandType::Register(register) => state.hints.get(register) == Some(&want),
                _ => false,
            },
            Some(have) => have == want,
        };
        let is_array = |want: Ty| ty(0).is_none_or(|have| have == want);

        if let Some((general, want)) = general_form(inst.opcode) {
            let fast = fits(0, want.clone()) && fits(1, want);
            return one(if fast { inst.opcode } else { general });
        }
        match inst.opcode {
            Opcode::IArrayGet => {
                let fast = is_array(Ty::IntArray) && fits(1, Ty::Int);
                one(if fast { inst.opcode } else { Opcode::GetIndex })
            }
            Opcode::IArraySet => {
                let fast = is_array(Ty::IntArray) && fits(1, Ty::Int) && fits(2, Ty::Int);
                one(if fast { inst.opcode } else { Opcode::ArraySet })
            }
            Opcode::FArraySet => {
                let fast = is_array(Ty::FloatArray) && fits(1, Ty::Int) && fits(2, Ty::Float);
                one(if fast { inst.opcode } else { Opcode::ArraySet })
            }
            // A variable that changes in a loop. Check it here, so that the loop can keep its type.
            Opcode::LoadConst => match (&operands[0], &operands[1]) {
                // The VM gives nil for a name it doesn't know, and the checker refuses the file. Say
                // nil, so that only a program that really gets here goes wrong.
                (OperandType::Function(name), dst) if !self.program.functions.contains_key(name) => {
                    let nil = OperandType::Constant(Value::Nil);
                    vec![Instruction::new(Opcode::LoadConst, vec![nil, dst.clone()])]
                }
                (OperandType::Register(_), OperandType::Register(dst)) if ty(0) == Some(Ty::Any) => {
                    match self.wanted(f, *dst) {
                        Some(want) => vec![cast(operands[0].clone(), want, *dst)],
                        None => one(inst.opcode),
                    }
                }
                _ => one(inst.opcode),
            },
            // These give nil for a zero divisor, so the result is only an int once it is checked.
            Opcode::Div | Opcode::Rem => match &operands[2] {
                OperandType::Register(dst)
                    if ty(0) == Some(Ty::Int)
                        && ty(1) == Some(Ty::Int)
                        && self.wanted(f, *dst) == Some(Ty::Int) =>
                {
                    let spare = OperandType::Register(state.spare);
                    let mut divide = inst.clone();
                    divide.operands[2] = spare.clone();
                    vec![divide, cast(spare, Ty::Int, *dst)]
                }
                _ => one(inst.opcode),
            },
            Opcode::Call | Opcode::Spawn => self.select_call(f, inst),
            _ => one(inst.opcode),
        }
    }

    /// The type that a register should have, unless it already holds something else too.
    fn wanted(&self, f: usize, register: usize) -> Option<Ty> {
        let state = &self.functions[f];
        let hint = state.hints.get(&register).filter(|ty| is_primitive(ty))?;
        let holds = !state.known[register] || state.types.registers[register] == *hint;
        holds.then(|| hint.clone())
    }

    fn select_call(&self, f: usize, inst: &Instruction) -> Vec<Instruction> {
        let args = &inst.operands[2..inst.operands.len() - 1];
        let trap = |message: String| {
            let message = OperandType::Constant(Value::String(message));
            vec![Instruction::new(Opcode::Trap, vec![message])]
        };
        // Call through an `any`, and leave the check of the arguments to the VM.
        let unproved = || {
            let spare = OperandType::Register(self.functions[f].spare);
            let mut call = inst.clone();
            let callee = std::mem::replace(&mut call.operands[0], spare.clone());
            vec![Instruction::new(Opcode::LoadConst, vec![callee, spare]), call]
        };
        match &inst.operands[0] {
            OperandType::Function(name) => match self.program.functions.get(name) {
                None => trap(format!("function '{}' not found", name)),
                Some(Callee { types: Some(types) }) if types.params.len() != args.len() => {
                    let (takes, got) = (types.params.len(), args.len());
                    trap(format!("'{}' takes {} argument(s), got {}", name, takes, got))
                }
                Some(Callee { types: Some(types) }) if types.this != Ty::Any => unproved(),
                _ => vec![inst.clone()],
            },
            callee => match self.operand_type(f, callee) {
                Some(Ty::Fn(sig)) if !self.arguments_fit(f, &sig, args) => unproved(),
                _ => vec![inst.clone()],
            },
        }
    }

    fn arguments_fit(&self, f: usize, sig: &FnSig, args: &[OperandType]) -> bool {
        sig.params.len() == args.len()
            && sig.params.iter().zip(args).all(|(want, arg)| {
                self.operand_type(f, arg).is_none_or(|have| accepts(want, &have))
            })
    }

    /// Find registers that some path reads before it writes them, and make them `any`. Returns
    /// whether there were none.
    fn widen_unwritten(&mut self, f: usize, function: &Function) -> bool {
        let mut copy = function.clone();
        self.rewrite(f, &mut copy);
        let types = copy.types.clone().unwrap();
        let is_closure = copy.fn_type == FunctionType::Closure;
        let steps: Result<Vec<Step>, String> = copy
            .instructions
            .iter()
            .map(|inst| step(&self.program, &types, is_closure, inst))
            .collect();
        // Code that breaks a rule stays as it is, for the VM to refuse with a message.
        let found = steps.and_then(|steps| read_before_written(&steps, &types.registers));
        let state = &mut self.functions[f];
        let before = state.unwritten.len();
        // Registers added by `rewrite` are always written first.
        state.unwritten.extend(
            found.unwrap_or_default().into_iter().map(|(r, _)| r).filter(|r| *r < state.spare),
        );
        state.unwritten.len() == before
    }

    /// Write the final code and types of a function.
    fn rewrite(&self, f: usize, function: &mut Function) {
        let state = &self.functions[f];
        let old = std::mem::take(&mut function.instructions);
        let is_closure = function.fn_type == FunctionType::Closure;
        let mut types = state.types.clone();

        let mut landings = HashSet::new();
        for (pc, inst) in old.iter().enumerate() {
            landings.extend(jump_operands(inst).filter_map(|(_, by)| verify::target(pc, by, old.len())));
        }

        let mut code: Vec<Instruction> = Vec::with_capacity(old.len());
        // Where each old instruction starts, and the old place of each new instruction that jumps.
        let mut starts = Vec::with_capacity(old.len());
        let mut jumps = Vec::new();
        // The register that holds the checked copy of a value, and which of them are up to date.
        let mut copies: HashMap<(usize, String), usize> = HashMap::new();
        let mut fresh: HashSet<usize> = HashSet::new();

        for (pc, inst) in old.iter().enumerate() {
            starts.push(code.len());
            if landings.contains(&pc) {
                fresh.clear();
            }
            for mut inst in self.select(f, inst) {
                let effect = step(&self.program, &types, is_closure, &inst).unwrap_or_default();
                for read in &effect.uses {
                    let have = types.registers[read.register].clone();
                    if have.flows_to(&read.want) {
                        continue;
                    }
                    let copy = *copies
                        .entry((read.register, read.want.to_string()))
                        .or_insert_with(|| {
                            types.registers.push(read.want.clone());
                            types.registers.len() - 1
                        });
                    if fresh.insert(copy) {
                        code.push(cast(OperandType::Register(read.register), read.want.clone(), copy));
                    }
                    match (&mut inst.operands[read.operand], read.item) {
                        (OperandType::RegisterList(registers), Some(item)) => registers[item] = copy,
                        (operand, _) => *operand = OperandType::Register(copy),
                    }
                }
                for (written, _) in &effect.writes {
                    for ((source, _), copy) in &copies {
                        if source == written {
                            fresh.remove(copy);
                        }
                    }
                }
                if jump_operands(&inst).next().is_some() {
                    jumps.push((code.len(), pc));
                }
                code.push(inst);
            }
        }

        for (new_pc, old_pc) in jumps {
            let moved: Vec<(usize, i64)> = jump_operands(&code[new_pc])
                .map(|(i, by)| match verify::target(old_pc, by, starts.len()) {
                    Some(target) => (i, starts[target] as i64 - new_pc as i64),
                    None => (i, by),
                })
                .collect();
            for (i, by) in moved {
                code[new_pc].operands[i] = OperandType::Offset(by);
            }
        }

        let spare_used = code.iter().any(|inst| inst.operands.contains(&OperandType::Register(state.spare)));
        if types.registers.len() == state.spare + 1 && !spare_used {
            types.registers.pop();
        }
        function.instructions = code;
        function.register_count = types.registers.len();
        function.types = Some(Arc::new(types));
    }
}

fn cast(value: OperandType, ty: Ty, dst: usize) -> Instruction {
    Instruction::new(Opcode::Cast, vec![value, OperandType::Type(ty), OperandType::Register(dst)])
}

/// The operands of an instruction that say where to jump, with their offsets.
fn jump_operands(inst: &Instruction) -> impl Iterator<Item = (usize, i64)> + '_ {
    let first = match inst.opcode {
        Opcode::Jump => 0,
        Opcode::JumpTrue | Opcode::JumpFalse => 1,
        // Operand 1 is the number of arms.
        Opcode::Match => 2,
        _ => inst.operands.len(),
    };
    inst.operands.iter().enumerate().skip(first).filter_map(|(i, operand)| match operand {
        OperandType::Offset(by) => Some((i, *by)),
        _ => None,
    })
}

/// The general form of a fast instruction, and the type that the fast one needs.
fn general_form(opcode: Opcode) -> Option<(Opcode, Ty)> {
    use Opcode::*;
    Some(match opcode {
        IAddRRR | IAddRCR => (Add, Ty::Int),
        ISubRRR | ISubRCR | ISubCRR => (Sub, Ty::Int),
        IMulRRR | IMulRCR => (Mul, Ty::Int),
        IDivRCR | IDivCRR => (Div, Ty::Int),
        IRemRCR | IRemCRR => (Rem, Ty::Int),
        IEqRRR | IEqRCR => (Eq, Ty::Int),
        ILtRRR | ILtRCR | ILtCRR => (Lt, Ty::Int),
        IGtRRR | IGtRCR | IGtCRR => (Gt, Ty::Int),
        FAddRRR | FAddRCR => (Add, Ty::Float),
        FSubRRR | FSubRCR | FSubCRR => (Sub, Ty::Float),
        FMulRRR | FMulRCR => (Mul, Ty::Float),
        FDivRRR | FDivRCR | FDivCRR => (Div, Ty::Float),
        FEqRRR | FEqRCR => (Eq, Ty::Float),
        FLtRRR | FLtRCR | FLtCRR => (Lt, Ty::Float),
        FGtRRR | FGtRCR | FGtCRR => (Gt, Ty::Float),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmm::bytecode::serde::{read_bytecode, write_bytecode};
    use vmm::vm::IonVM;

    /// Compile a program and put it through a file, as `ionvm` would get it.
    fn build(source: &str) -> Bytecode {
        let mut file = Vec::new();
        write_bytecode(&mut file, &crate::compile(source).expect("compiles")).unwrap();
        let bytecode = read_bytecode(&mut file.as_slice()).unwrap();
        verify::verify(&bytecode).expect("the load-time checker accepts it");
        bytecode
    }

    fn run(source: &str) -> Result<Value, String> {
        let mut vm = IonVM::new(build(source))?;
        vm.run()?;
        Ok(vm.entrypoint_return().unwrap())
    }

    fn find<'a>(bytecode: &'a Bytecode, name: &str) -> (&'a Function, &'a FnTypes) {
        let function = bytecode.functions.iter().find(|f| f.name.ends_with(name)).unwrap();
        (function, function.types.as_ref().unwrap())
    }

    fn count(function: &Function, opcode: Opcode) -> usize {
        function.instructions.iter().filter(|inst| inst.opcode == opcode).count()
    }

    #[test]
    fn a_loop_over_ints_needs_no_checks() {
        let bytecode = build(
            r#"
            fn step(a, b):
                return a * 3 + b
            fn main() -> Int:
                let s = 0
                let i = 0
                while i < 10:
                    s = step(s, i)
                    i = i + 1
                return s
            "#,
        );
        let (step, types) = find(&bytecode, "step");
        assert_eq!((types.params.as_slice(), &types.ret), (&[Ty::Int, Ty::Int][..], &Ty::Int));
        assert_eq!(count(step, Opcode::Cast), 0);
        let (main, types) = find(&bytecode, "main");
        assert_eq!(count(main, Opcode::Cast), 0);
        let written = main.instructions.iter().filter(|inst| inst.opcode == Opcode::IAddRCR);
        assert_eq!(written.count(), 1);
        assert_eq!(types.ret, Ty::Int);
    }

    #[test]
    fn structs_and_enums_get_layouts() {
        let bytecode = build(
            r#"
            struct Point:
                x: Int
                name: String
                items: Array[Int]
            enum Shape:
                dot
                circle(Float)
                at(Point)
            fn main() -> Int:
                let p = Point(1, "a", [1, 2])
                return p.x
            "#,
        );
        let layouts = bytecode.layouts.as_ref().unwrap();
        let named = |name: &str| layouts.iter().find(|layout| layout.name.ends_with(name)).unwrap();
        let point = named("Point");
        assert_eq!(point.field("x"), Some(&Ty::Int));
        assert_eq!(point.field("name"), Some(&Ty::Text));
        assert_eq!(point.field("items"), Some(&Ty::IntArray));
        assert_eq!(named("Shape").variant("dot"), Some(&[][..]));
        assert_eq!(named("Shape").variant("circle"), Some(&[Ty::Float][..]));
        assert_eq!(named("Shape").variant("at"), Some(&[Ty::Named(point.id)][..]));
        // A type parameter can be anything.
        assert_eq!(named("Option").variant("some"), Some(&[Ty::Any][..]));
    }

    #[test]
    fn a_function_that_gets_two_kinds_of_struct_takes_any() {
        let source = r#"
            struct A:
                x: Int
            struct B:
                x: Int
            fn read(p: A) -> Int:
                return p.x + 1
            fn main() -> Int:
                return read(A(1)) + read(B(2)) + read((x: 3))
            "#;
        assert_eq!(find(&build(source), "read").1.params, [Ty::Any]);
        assert_eq!(run(source), Ok(Value::Int(9)));
    }

    #[test]
    fn an_array_that_isnt_an_int_array_keeps_its_values() {
        let source = r#"
            fn sum(xs):
                let s = 0
                let i = 0
                while i < len(xs):
                    s = s + xs[i]
                    i = i + 1
                return s
            fn main() -> Int:
                let xs = []
                xs.push(4)
                xs.push(5)
                return sum(xs)
            "#;
        assert_eq!(run(source), Ok(Value::Int(9)));
    }

    #[test]
    fn a_result_that_isnt_what_was_promised_ends_the_process() {
        let source = r#"
            fn divide(a: Int, b: Int) -> Int:
                return a / b
            fn main() -> Int:
                return divide(6, 3) + divide(1, 0)
            "#;
        assert!(run(source).unwrap_err().contains("division by zero"));
    }

    #[test]
    fn functions_on_numbers_run_as_native_code() {
        let source = r#"
            fn gcd(a: Int, b: Int) -> Int:
                if b == 0:
                    return a
                return gcd(b, a % b)
            fn series(n: Int) -> Float:
                let total = 0.0
                let i = 0
                while i < n:
                    total = total * 0.5 + 1.0
                    i = i + 1
                return total
            fn main() -> Float:
                if gcd(1071, 462) == 21:
                    return series(10000)
                return 0.0
            "#;
        let mut vm = IonVM::new_native(build(source)).unwrap();
        let native = vm.scheduler.native.as_ref().unwrap();
        for name in ["gcd", "series", "main"] {
            assert!(!native.skipped().iter().any(|(skipped, _)| skipped.ends_with(name)), "{name}");
        }
        vm.run().unwrap();
        assert_eq!(vm.entrypoint_return(), run(source).ok());
    }

    /// Run on the interpreter, as native code, and as native code that is checked at every step.
    fn run_all(source: &str) -> Result<Value, String> {
        let interpreted = run(source);
        for engine in [IonVM::new_native, IonVM::new_native_checked] {
            let mut vm = engine(build(source)).unwrap();
            let native = vm.run().map(|()| vm.entrypoint_return().unwrap());
            assert_eq!(native, interpreted);
        }
        interpreted
    }

    #[test]
    fn a_result_from_the_vm_reaches_every_engine() {
        let source = r#"
            fn half(text: String) -> Result[Int, String]:
                return match text.to_int():
                    :ok(n) => :ok(n / 2)
                    :err(e) => :err(e)
            fn main() -> Int:
                let a = match half("10"):
                    :ok(n) => n
                    :err(_) => -1
                let b = match half("zz"):
                    :ok(n) => n
                    :err(_) => -1
                return a * 10 + b
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(49)));
    }

    #[test]
    fn try_unwraps_an_ok_and_returns_the_err() {
        let source = r#"
            fn increment(text: String) -> Result[Int, String]:
                let n = try text.to_int()
                return :ok(n + 1)
            fn main() -> Int:
                let a = increment("41").unwrap_or(0)
                let b = match increment("zz"):
                    :ok(_) => 0
                    :err(_) => 100
                return a + b
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(142)));
    }

    #[test]
    fn catch_matches_the_error_and_rethrow_passes_it_on() {
        let source = r#"
            fn read(text: String) -> Result[Int, String]:
                let n = catch text.to_int():
                    "invalid digit found in string" => -1
                    e => rethrow
                return :ok(n)
            fn must_be_num(text: String) -> Result[Int, String]:
                let n = catch text.to_int():
                    _ => rethrow
                return :ok(n)
            fn main() -> Int:
                let a = read("7").unwrap_or(0)
                let b = read("zz").unwrap_or(0)
                let c = must_be_num("zz").unwrap_or(1000)
                return a * 10000 + b * 100 + c
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(70000 - 100 + 1000)));
    }

    #[test]
    fn catch_covers_each_case_of_an_enum_error() {
        let source = r#"
            enum Bad:
                empty
                big(Int)
            fn check(n: Int) -> Result[Int, Bad]:
                if n == 0:
                    return :err(:empty)
                if n > 10:
                    return :err(:big(n))
                return :ok(n)
            fn run(n: Int) -> Int:
                return catch check(n):
                    :empty => -1
                    :big(m) => m * 2
            fn main() -> Int:
                return run(3) * 10000 + run(0) * 100 + run(20)
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(30000 - 100 + 40)));
    }

    #[test]
    fn an_error_that_reaches_the_top_of_main_ends_the_process() {
        // `try` in a main that doesn't return a Result, in one that does, and a `rethrow`.
        for source in [
            "fn main() -> Int:\n    let n = try \"zz\".to_int()\n    return n\n",
            "fn main() -> Result[Int, String]:\n    let n = try \"zz\".to_int()\n    return :ok(n)\n",
            "fn main() -> Int:\n    return catch \"zz\".to_int():\n        \"other\" => 0\n        e => rethrow\n",
        ] {
            let error = run_all(source).unwrap_err();
            assert!(error.contains("in 'main': invalid digit found in string"), "{error}");
        }
    }

    #[test]
    fn a_catch_in_main_can_recover_and_a_try_that_succeeds_goes_on() {
        let source = r#"
            fn main() -> Int:
                let a = try "40".to_int()
                let b = catch "zz".to_int():
                    _ => 2
                return a + b
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(42)));
        let vm = IonVM::new_native(build(source)).unwrap();
        let native = vm.scheduler.native.as_ref().unwrap();
        assert!(!native.skipped().iter().any(|(skipped, _)| skipped.ends_with("main")), "{:?}", native.skipped());
    }

    #[test]
    fn a_rethrow_arm_covers_the_rest_of_the_error_type() {
        let source = r#"
            enum Bad:
                empty
                big(Int)
            fn check(n: Int) -> Result[Int, Bad]:
                if n == 0:
                    return :err(:empty)
                return :err(:big(n))
            fn run(n: Int) -> Result[Int, Bad]:
                let v = catch check(n):
                    :empty => 7
                    _ => rethrow
                return :ok(v)
            fn main() -> Int:
                let a = run(0).unwrap_or(-1)
                let b = run(5).unwrap_or(-1)
                return a * 10 + b
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(69)));
    }

    #[test]
    fn a_catch_that_leaves_an_error_uncovered_is_refused() {
        let text_only = r#"
            fn main() -> Int:
                return catch "x".to_int():
                    "nope" => 0
            "#;
        let error = crate::compile(text_only).err().expect("refused").to_string();
        assert!(error.contains("'catch' does not cover every error"), "{error}");

        let missing_case = r#"
            enum Bad:
                empty
                big(Int)
            fn check(n: Int) -> Result[Int, Bad]:
                return :err(:empty)
            fn main() -> Int:
                return catch check(1):
                    :empty => 0
            "#;
        let error = crate::compile(missing_case).err().expect("refused").to_string();
        assert!(error.contains("missing :big"), "{error}");
    }

    #[test]
    fn rethrow_outside_a_catch_is_refused() {
        let source = r#"
            fn f() -> Result[Int, String]:
                return rethrow
            "#;
        assert!(crate::compile(source).is_err());
    }

    #[test]
    fn get_and_div_give_results_on_every_engine() {
        let source = r#"
            fn main() -> Int:
                let items = [10, 20, 30]
                let a = items.get(1).unwrap_or(-1)
                let b = items.get(3).unwrap_or(-1)
                let c = 7.div(2).unwrap_or(-1)
                let d = 7.div(0).unwrap_or(-1)
                let text = match items.get(-2):
                    :ok(_) => ""
                    :err(e) => e
                return a * 1000000 + b * 100000 + c * 10000 + d * 1000 + text.length
            "#;
        // 20 * 1000000, -1 * 100000, 3 * 10000, -1 * 1000, "index -2 is outside an array of length 3" (40)
        assert_eq!(run_all(source), Ok(Value::Int(20_000_000 - 100_000 + 30_000 - 1_000 + 40)));
        let vm = IonVM::new_native(build(source)).unwrap();
        let native = vm.scheduler.native.as_ref().unwrap();
        assert!(!native.skipped().iter().any(|(skipped, _)| skipped.ends_with("main")), "{:?}", native.skipped());
    }

    #[test]
    fn an_index_out_of_range_and_a_zero_divisor_end_the_process() {
        let index = "fn main() -> Int:\n    let items = [1, 2, 3]\n    return items[7]\n";
        assert!(run(index).unwrap_err().contains("index 7 is outside an array of length 3"));
        let divide = "fn split(a: Int, b: Int) -> Int:\n    return a / b\nfn main() -> Int:\n    return split(1, 0)\n";
        assert!(run(divide).unwrap_err().contains("division by zero"));
    }

    #[test]
    fn processes_count_together_in_a_shared_array() {
        let source = r#"
            fn count(counts: shared [Int], n: Int):
                let i = 0
                while i < n:
                    counts.add(0, 1)
                    i = i + 1
            fn worker(counts: shared [Int]):
                count(counts, 1000)
                send(0, 1)
            fn main() -> Int:
                let counts = share([0, 0])
                spawn worker(counts)
                spawn worker(counts)
                receive()
                receive()
                counts[1] = counts[0] + counts.length
                if counts.swap_if(0, 1999, 5):
                    return -1
                if counts.swap_if(0, 2000, 5):
                    return counts[0] + counts[1]
                return -2
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(2007)));
        assert_eq!(find(&build(source), "count").1.params, [Ty::SharedInts, Ty::Int]);
    }

    #[test]
    fn processes_share_bools() {
        let source = r#"
            fn worker(flags: shared [Bool]):
                flags[1] = true
                if flags.swap_if(2, false, true):
                    send(0, 1)
                else:
                    send(0, 0)
            fn main() -> Int:
                let flags = share([true, false, false])
                spawn worker(flags)
                let swapped = receive()
                if flags[0] and flags[1] and flags[2]:
                    return swapped * 10 + flags.length
                return -1
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(13)));
        assert_eq!(find(&build(source), "worker").1.params, [Ty::SharedBools]);
    }

    #[test]
    fn processes_share_a_struct_of_numbers() {
        let source = r#"
            struct Stats:
                count: Int
                total: Float
                done: Bool
            fn worker(stats: shared Stats, n: Int):
                let i = 0
                while i < n:
                    stats.add("count", 1)
                    stats.add("total", 0.5)
                    i = i + 1
                send(0, 1)
            fn main() -> Float:
                let stats = share(Stats(0, 0.0, false))
                spawn worker(stats, 100)
                spawn worker(stats, 100)
                receive()
                receive()
                stats.done = true
                if stats.swap_if("count", 200, 7) and stats.done and stats.count == 7:
                    return stats.total
                return -1.0
            "#;
        assert_eq!(run_all(source), Ok(Value::Float(100.0)));
        let built = build(source);
        let worker = find(&built, "worker").1;
        assert!(matches!(worker.params[..], [Ty::SharedStruct(_), Ty::Int]), "{:?}", worker.params);
    }

    #[test]
    fn a_shared_struct_is_not_a_copy() {
        let source = r#"
            struct Point:
                x: Int
                y: Int
            fn main() -> Int:
                let p = Point(1, 2)
                let shared_p = share(p)
                p.x = 50
                shared_p.y = 40
                return shared_p.x + shared_p.y + p.y
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(43)));
    }

    #[test]
    fn structs_inside_structs_are_copied_whole() {
        let source = r#"
            struct Point:
                x: Int
                y: Int
            struct Line:
                start: Point
                end: Point
            fn length2(l: Line) -> Int:
                let dx = l.end.x - l.start.x
                let dy = l.end.y - l.start.y
                return dx * dx + dy * dy
            fn worker(l: Line):
                l.start.x = 100
                send(0, l)
            fn main() -> Int:
                let l = Line(Point(0, 0), Point(3, 4))
                spawn worker(l)
                let moved = receive()
                l.end.y = 5
                return length2(l) * 1000 + moved.start.x + l.start.x
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(34100)));
    }

    #[test]
    fn a_shared_struct_holds_structs() {
        let source = r#"
            struct Point:
                x: Int
                y: Float
            struct Line:
                start: Point
                end: Point
                done: Bool
            fn worker(line: shared Line):
                let start = line.start
                start.x = 7
                line.end.add("x", 10)
                line.end = Point(line.end.x + 1, 2.5)
                line.done = true
                send(0, 1)
            fn main() -> Int:
                let plain = Line(Point(1, 0.5), Point(2, 1.5), false)
                let line = share(plain)
                plain.start.x = 99
                spawn worker(line)
                receive()
                if line.done and line.end.y == 2.5 and line.start.y == 0.5:
                    return line.start.x * 100 + line.end.x
                return -1
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(713)));
    }

    #[test]
    fn a_struct_that_holds_text_or_arrays_cannot_be_shared() {
        let error = |source: &str| crate::compile(source).unwrap_err().to_string();
        let text = error(
            "struct Tag:\n    name: String\nstruct Box:\n    tag: Tag\nfn main():\n    share(Box(Tag(\"a\")))\n",
        );
        assert!(text.contains("but 'name' is String"), "{text}");
        let items = error("struct Box:\n    items: Array[Int]\nfn main():\n    share(Box([1]))\n");
        assert!(items.contains("but 'items' is"), "{items}");
    }

    #[test]
    fn only_structs_of_numbers_and_bools_can_be_shared() {
        let error = |source: &str| crate::compile(source).unwrap_err().to_string();
        let text = error("struct Named:\n    name: String\nfn main():\n    share(Named(\"a\"))\n");
        assert!(text.contains("A shared struct holds Int, Float, Bool and struct fields, but 'name' is String"), "{text}");
        let missing = error(
            "struct P:\n    x: Int\nfn main():\n    let p = share(P(1))\n    p.z = 2\n",
        );
        assert!(!missing.is_empty());
        let wrong = error("struct P:\n    x: Int\nfn main():\n    let p = share(P(1))\n    p.x = 1.5\n");
        assert!(!wrong.is_empty());
    }

    #[test]
    fn receive_with_arms_skips_messages_that_do_not_fit_and_keeps_them_in_order() {
        let source = r#"
            fn main() -> Int:
                send(0, 1)
                send(0, 2)
                send(0, 3)
                let picked = receive:
                    3 => 30
                let first = receive
                let second = receive
                return picked * 100 + first * 10 + second
            "#;
        // 3 is taken out of the middle of the mailbox; 1 and 2 are still there, in order.
        assert_eq!(run_all(source), Ok(Value::Int(3012)));
    }

    #[test]
    fn receive_with_arms_waits_for_a_message_from_another_process() {
        let source = r#"
            fn worker(parent: Int):
                send(parent, 1)
                send(parent, 2)
                send(parent, 3)
            fn main() -> Int:
                spawn worker(0)
                let two = receive:
                    2 => 20
                let three = receive:
                    3 => 30
                let one = receive
                return two * 100 + three * 10 + one
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(2301)));
    }

    #[test]
    fn receive_with_arms_can_match_on_the_shape_of_a_message() {
        let source = r#"
            fn worker(parent: Int):
                send(parent, "noise")
                send(parent, (kind: "reply", value: 41))
            fn main() -> Int:
                spawn worker(0)
                let v = receive:
                    (kind: "reply", value: n) => n + 1
                let rest = receive
                if rest == "noise":
                    return v
                return -1
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(42)));
    }

    #[test]
    fn receive_with_an_after_arm_runs_it_when_nothing_fits_in_time() {
        let source = r#"
            fn main() -> Int:
                send(0, 1)
                let a = receive:
                    9 => 9
                    after 30 => -1
                let kept = receive
                let b = receive:
                    1 => 100
                    after 30 => -2
                return a * 1000 + kept
            "#;
        // The 1 stays in the mailbox while the receive times out, and the next `receive` takes it.
        // After that the mailbox is empty, so the last receive times out too (b is -2, unused).
        assert_eq!(run_all(source), Ok(Value::Int(-999)));
    }

    #[test]
    fn a_function_passed_as_a_value_is_called_by_every_engine() {
        // Calling a function value is the indirect call that used to trip a debug-only check in Cranelift
        // (the block of the refused call was left open), and the prelude's Option and Result use it too.
        let source = r#"
            fn twice(f, x: Int) -> Int:
                return f(f(x))
            fn inc(n: Int) -> Int:
                return n + 1
            fn main() -> Int:
                return twice(inc, 5)
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(7)));
    }

    #[test]
    fn a_receive_in_a_loop_takes_each_kind_in_turn() {
        let source = r#"
            fn worker(parent: Int):
                let i = 0
                while i < 20:
                    send(parent, i)
                    i = i + 1
            fn main() -> Int:
                spawn worker(0)
                let odd = 0
                let i = 1
                while i < 20:
                    odd = odd + receive:
                        n => n
                    i = i + 2
                return odd
            "#;
        // Takes whatever comes first 10 times: 0 + 1 + ... + 9 = 45.
        assert_eq!(run_all(source), Ok(Value::Int(45)));
    }

    #[test]
    fn a_normal_array_is_copied_to_another_process() {
        let source = r#"
            fn worker(items: [Int]):
                items[0] = 99
                send(0, items)
            fn main() -> Int:
                let items = [1]
                spawn worker(items)
                let changed = receive()
                return changed[0] + items[0]
            "#;
        assert_eq!(run_all(source), Ok(Value::Int(100)));
    }

    #[test]
    fn an_array_that_was_filled_with_push_can_be_shared() {
        let source = r#"
            fn main() -> Float:
                let items = []
                items.push(1.5)
                items.push(2.0)
                let halves = share(items)
                items[0] = 100.0
                return halves[0] + halves.add(1, 1.0) + halves[1]
            "#;
        assert_eq!(run_all(source), Ok(Value::Float(6.5)));
    }

    #[test]
    fn only_arrays_of_numbers_can_be_shared() {
        let error = |source: &str| crate::compile(source).unwrap_err().to_string();
        let texts = error("fn main():\n    share([\"a\"])\n");
        assert!(texts.contains("A shared array holds Int, Float or Bool items, not String"), "{texts}");
        let unknown = error("fn f(items):\n    share(items)\nfn main():\n    f([1])\n");
        assert!(unknown.contains("give it a type"), "{unknown}");
        let push = error("fn main():\n    let a = share([1])\n    a.push(2)\n");
        assert!(push.contains("shared [Int]"), "{push}");
    }

    #[test]
    fn a_function_that_can_return_nil_returns_any() {
        let source = r#"
            fn find(xs: Array[String], word: String):
                let i = 0
                while i < len(xs):
                    if xs[i] == word:
                        return i
                    i = i + 1
                return nil
            fn main():
                return find(["a", "b"], "z")
            "#;
        assert_eq!(find(&build(source), "find").1.ret, Ty::Any);
        assert_eq!(run(source), Ok(Value::Nil));
    }

    #[test]
    fn a_type_cannot_be_changed_but_one_object_can() {
        let program = |target: &str| {
            format!(
                r#"
            struct Dog:
                age: Int
            impl Dog:
                fn hi() -> Int:
                    return self.age
            fn other() -> Int:
                return 99
            fn main() -> Int:
                let a = Dog(1)
                let b = Dog(2)
                {target}.hi = other
                return a.hi() * 100 + b.hi()
            "#
            )
        };
        assert_eq!(run_all(&program("a")), Ok(Value::Int(9902)));
        // It keeps its method when it goes to another process.
        let sent = program("a").replace("return a.hi() * 100", "spawn worker(a)\n                return receive() * 100")
            + "\n            fn hi(dog: Dog) -> Int:\n                return dog.hi()\n"
            + "            fn worker(dog: Dog):\n                send(0, hi(dog))\n";
        assert_eq!(run_all(&sent), Ok(Value::Int(9902)));
        assert!(run(&program("Dog")).unwrap_err().contains("can't change 'hi' of a type"));
    }

    #[test]
    fn closures_methods_and_matches_pass_the_checker() {
        let source = r#"
            struct Box:
                n: Int
            impl Box:
                fn plus(k: Int) -> Int:
                    return self.n + k
            enum Shape:
                dot
                rect(Int, Int)
            fn area(s: Shape) -> Int:
                return match s:
                    :dot => 0
                    :rect(w, h) => w * h
            fn twice(f, x):
                return f(f(x))
            fn main() -> Int:
                let k = 10
                let add = fn(x):
                    return x + k
                let total = 0
                total = total + twice(add, 1)
                total = total + Box(3).plus(4)
                return total + area(:rect(3, 4)) + area(:dot)
            "#;
        assert_eq!(run(source), Ok(Value::Int(21 + 7 + 12)));
    }

    #[test]
    fn every_example_passes_the_checker() {
        let examples = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        let mut checked = 0;
        for entry in std::fs::read_dir(examples).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|extension| extension != "mesh") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            // Some examples don't compile. That isn't what this test is about.
            if let Ok(bytecode) = crate::compile_with_path(&source, Some(&path)) {
                assert_eq!(verify::verify(&bytecode), Ok(()), "{}", path.display());
                checked += 1;
            }
        }
        assert!(checked >= 4, "only {checked} examples compiled");
    }
}
