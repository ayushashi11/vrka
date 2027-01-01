use super::ty::*;
use crate::mir::ssa::*;
use crate::syntax::StructPatternNode;
use crate::syntax::cst::{BinOp, EnumDef, LitVal, PatternNode, PatternSegment, TypeAnn, UnaryOp};
use std::collections::HashMap;

fn option_type(inner: Type) -> Type {
    Type::Variant {
        cases: HashMap::from([
            ("some".to_string(), vec![inner]),
            ("none".to_string(), Vec::new()),
        ]),
        row: None,
    }
}

fn result_type(ok: Type, err: Type) -> Type {
    Type::Variant {
        cases: HashMap::from([("ok".to_string(), vec![ok]), ("err".to_string(), vec![err])]),
        row: None,
    }
}
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq)]
pub enum TypeError {
    #[error("Type mismatch: cannot unify '{0}' with '{1}'")]
    Mismatch(Type, Type),

    #[error("Occurs check failed: type variable {0} occurs in {1}")]
    OccursCheck(TypeVarId, Type),

    #[error("Field '{field}' does not exist on type '{ty}'")]
    MissingField { field: String, ty: Type },

    #[error("Cannot index into non-array type '{0}'")]
    NotIndexable(Type),

    #[error("Function '{name}' expected {expected} arguments, but received {found}")]
    ArityMismatch {
        name: String,
        expected: usize,
        found: usize,
    },

    #[error("Undefined type '{name}'")]
    UndefinedType { name: String },

    #[error("Cannot perform operation '{op}' on type '{ty}'")]
    UnsupportedOp { op: String, ty: Type },

    #[error("Type inference error: {0}")]
    Custom(String),
}

pub struct TypeEnv {
    pub subst: HashMap<TypeVarId, Type>,
    pub next_var: usize,
    pub next_row: usize,
    pub enum_defs: HashMap<String, EnumDef>,
    pub struct_types: HashMap<String, Type>,
}

impl TypeEnv {
    pub fn new() -> Self {
        Self {
            subst: HashMap::new(),
            next_var: 0,
            next_row: 0,
            enum_defs: HashMap::new(),
            struct_types: HashMap::new(),
        }
    }

    pub fn fresh_var(&mut self) -> Type {
        let id = TypeVarId(self.next_var);
        self.next_var += 1;
        Type::Var(id)
    }

    pub fn fresh_row(&mut self) -> RowVarId {
        let id = RowVarId(self.next_row);
        self.next_row += 1;
        id
    }

    pub fn resolve(&self, ty: &Type) -> Type {
        match ty {
            Type::Var(v) => {
                if let Some(target) = self.subst.get(v) {
                    self.resolve(target)
                } else {
                    ty.clone()
                }
            }
            Type::Array(inner) => Type::Array(Box::new(self.resolve(inner))),
            Type::Shared(inner) => Type::Shared(Box::new(self.resolve(inner))),
            Type::SharedStruct(inner) => Type::SharedStruct(Box::new(self.resolve(inner))),
            Type::Tuple(items) => Type::Tuple(items.iter().map(|t| self.resolve(t)).collect()),
            Type::Fn { params, ret } => Type::Fn {
                params: params.iter().map(|p| self.resolve(p)).collect(),
                ret: Box::new(self.resolve(ret)),
            },
            Type::Record { fields, row } => {
                let resolved_fields = fields
                    .iter()
                    .map(|(k, v)| (k.clone(), self.resolve(v)))
                    .collect();
                Type::Record {
                    fields: resolved_fields,
                    row: *row,
                }
            }
            Type::Variant { cases, row } => {
                let resolved_cases = cases
                    .iter()
                    .map(|(tag, args)| {
                        (tag.clone(), args.iter().map(|a| self.resolve(a)).collect())
                    })
                    .collect();
                Type::Variant {
                    cases: resolved_cases,
                    row: *row,
                }
            }
            other => other.clone(),
        }
    }

    pub fn unify(&mut self, t1: &Type, t2: &Type) -> Result<(), TypeError> {
        let t1 = self.resolve(t1);
        let t2 = self.resolve(t2);

        if t1 == t2 {
            return Ok(());
        }

        match (&t1, &t2) {
            (Type::Var(v1), _) => self.bind_var(*v1, &t2),
            (_, Type::Var(v2)) => self.bind_var(*v2, &t1),

            // Duck typing: IntArray is compatible with Array[Int]
            (Type::IntArray, Type::Array(elem)) | (Type::Array(elem), Type::IntArray) => {
                self.unify(elem, &Type::Int)
            }

            // Duck typing: FloatArray is compatible with Array[Float]
            (Type::FloatArray, Type::Array(elem)) | (Type::Array(elem), Type::FloatArray) => {
                self.unify(elem, &Type::Float)
            }

            (Type::Array(e1), Type::Array(e2))
            | (Type::Shared(e1), Type::Shared(e2))
            | (Type::SharedStruct(e1), Type::SharedStruct(e2)) => self.unify(e1, e2),

            // Duck typing: a shared struct has its fields, like the struct.
            (Type::Record { row: Some(_), .. }, Type::SharedStruct(inner))
            | (Type::SharedStruct(inner), Type::Record { row: Some(_), .. }) => {
                let record = if matches!(t1, Type::Record { .. }) { t1.clone() } else { t2.clone() };
                self.unify(&record, inner)
            }

            (Type::Tuple(items1), Type::Tuple(items2)) if items1.len() == items2.len() => {
                for (a, b) in items1.iter().zip(items2.iter()) {
                    self.unify(a, b)?;
                }
                Ok(())
            }

            // Row Polymorphism for Records (Duck typing on fields)
            (
                Type::Record {
                    fields: f1,
                    row: r1,
                },
                Type::Record {
                    fields: f2,
                    row: r2,
                },
            ) => {
                // Unify common fields
                for (k, v1) in f1 {
                    if let Some(v2) = f2.get(k) {
                        self.unify(v1, v2)?;
                    }
                }
                // If f1 is closed (r1.is_none()), it cannot satisfy fields required by f2 that f1 doesn't have
                if r1.is_none() {
                    for k in f2.keys() {
                        if !f1.contains_key(k) {
                            return Err(TypeError::MissingField {
                                field: k.clone(),
                                ty: t1.clone(),
                            });
                        }
                    }
                }
                // If f2 is closed (r2.is_none()), it cannot satisfy fields required by f1 that f2 doesn't have
                if r2.is_none() {
                    for k in f1.keys() {
                        if !f2.contains_key(k) {
                            return Err(TypeError::MissingField {
                                field: k.clone(),
                                ty: t2.clone(),
                            });
                        }
                    }
                }
                Ok(())
            }

            // Row Polymorphism for Variants (Duck typing on enum tags)
            (Type::Variant { cases: c1, row: r1 }, Type::Variant { cases: c2, row: r2 }) => {
                for (tag, args1) in c1 {
                    if let Some(args2) = c2.get(tag) {
                        if args1.len() != args2.len() {
                            return Err(TypeError::Mismatch(t1, t2));
                        }
                        for (a, b) in args1.iter().zip(args2.iter()) {
                            self.unify(a, b)?;
                        }
                    }
                }
                if r1.is_none() && r2.is_none() && c1.len() != c2.len() {
                    return Err(TypeError::Mismatch(t1, t2));
                }
                Ok(())
            }

            (
                Type::Fn {
                    params: p1,
                    ret: r1,
                },
                Type::Fn {
                    params: p2,
                    ret: r2,
                },
            ) if p1.len() == p2.len() => {
                for (a, b) in p1.iter().zip(p2.iter()) {
                    self.unify(a, b)?;
                }
                self.unify(r1, r2)
            }

            _ => Err(TypeError::Mismatch(t1, t2)),
        }
    }

    fn bind_var(&mut self, var: TypeVarId, ty: &Type) -> Result<(), TypeError> {
        if self.occurs_in(var, ty) {
            return Err(TypeError::OccursCheck(var, ty.clone()));
        }
        self.subst.insert(var, ty.clone());
        Ok(())
    }

    fn occurs_in(&self, var: TypeVarId, ty: &Type) -> bool {
        match self.resolve(ty) {
            Type::Var(v) => v == var,
            Type::Array(inner) | Type::Shared(inner) | Type::SharedStruct(inner) => {
                self.occurs_in(var, &inner)
            }
            Type::Tuple(items) => items.iter().any(|t| self.occurs_in(var, t)),
            Type::Fn { params, ret } => {
                params.iter().any(|p| self.occurs_in(var, p)) || self.occurs_in(var, &ret)
            }
            Type::Record { fields, .. } => fields.values().any(|t| self.occurs_in(var, t)),
            Type::Variant { cases, .. } => cases.values().flatten().any(|t| self.occurs_in(var, t)),
            _ => false,
        }
    }

    pub fn type_from_ann(&self, ann: &TypeAnn) -> Type {
        self.type_from_ann_with_generics(ann, &HashMap::new())
    }

    fn type_from_ann_with_generics(&self, ann: &TypeAnn, generics: &HashMap<String, Type>) -> Type {
        match ann {
            TypeAnn::Named { name, args, .. } => {
                if let Some(ty) = generics.get(name) {
                    return ty.clone();
                }
                match name.as_str() {
                    "Int" => Type::Int,
                    "Float" => Type::Float,
                    "Bool" => Type::Bool,
                    "String" => Type::String,
                    "Unit" => Type::Unit,
                    "Nil" => Type::Nil,
                    "IntArray" => Type::IntArray,
                    "FloatArray" => Type::FloatArray,
                    "Array" | "List" => {
                        if let Some(inner) = args.first() {
                            Type::Array(Box::new(self.type_from_ann_with_generics(inner, generics)))
                        } else {
                            Type::Array(Box::new(Type::Int))
                        }
                    }
                    // `shared [Int]`
                    "shared" if args.len() == 1 => {
                        Type::Shared(Box::new(self.type_from_ann_with_generics(&args[0], generics)))
                    }
                    // `shared Point`
                    SHARED_STRUCT if args.len() == 1 => Type::SharedStruct(Box::new(
                        self.type_from_ann_with_generics(&args[0], generics),
                    )),
                    _ => {
                        if let Some(enum_def) = self.enum_defs.get(name) {
                            let enum_generics: HashMap<_, _> = enum_def
                                .type_params
                                .iter()
                                .zip(args.iter())
                                .map(|(param, arg)| {
                                    (
                                        param.clone(),
                                        self.type_from_ann_with_generics(arg, generics),
                                    )
                                })
                                .collect();
                            let cases = enum_def
                                .variants
                                .iter()
                                .map(|variant| {
                                    (
                                        variant.name.clone(),
                                        variant
                                            .payload
                                            .iter()
                                            .map(|payload| {
                                                self.type_from_ann_with_generics(
                                                    payload,
                                                    &enum_generics,
                                                )
                                            })
                                            .collect(),
                                    )
                                })
                                .collect();
                            Type::Variant { cases, row: None }
                        } else if let Some(struct_type) = self.struct_types.get(name) {
                            struct_type.clone()
                        } else {
                            Type::Record {
                                fields: HashMap::new(),
                                row: None,
                            }
                        }
                    }
                }
            }
            TypeAnn::Tuple(items, _) => Type::Tuple(
                items
                    .iter()
                    .map(|i| self.type_from_ann_with_generics(i, generics))
                    .collect(),
            ),
            TypeAnn::Fn { params, ret, .. } => Type::Fn {
                params: params
                    .iter()
                    .map(|p| self.type_from_ann_with_generics(p, generics))
                    .collect(),
                ret: Box::new(self.type_from_ann_with_generics(ret, generics)),
            },
        }
    }
}

pub struct TypeInferrer {
    pub env: TypeEnv,
    pub val_types: HashMap<ValueId, Type>,
    pub val_ops: HashMap<ValueId, SsaOp>,
    pub globals: HashMap<String, Type>,
    struct_fields: HashMap<String, Vec<(String, Type)>>,
    enum_methods: HashMap<String, HashMap<String, EnumMethod>>,
    enum_method_receivers: HashMap<String, Type>,
    active_this_type: Option<Type>,
    /// Source position of the instruction or terminator whose constraint
    /// first failed; set when `infer_function` returns an error.
    pub error_span: Option<crate::syntax::token::Span>,
}

#[derive(Clone)]
struct EnumMethod {
    receiver: Type,
    signature: Type,
}

impl TypeInferrer {
    pub fn new() -> Self {
        Self {
            env: TypeEnv::new(),
            val_types: HashMap::new(),
            val_ops: HashMap::new(),
            globals: HashMap::new(),
            struct_fields: HashMap::new(),
            enum_methods: HashMap::new(),
            enum_method_receivers: HashMap::new(),
            active_this_type: None,
            error_span: None,
        }
    }

    /// Only numbers and bools can be in a shared array.
    fn shareable(&self, item: &Type) -> Result<(), TypeError> {
        match self.env.resolve(item) {
            Type::Int | Type::Float | Type::Bool | Type::Var(_) => Ok(()),
            other => Err(TypeError::Custom(format!(
                "A shared array holds Int, Float or Bool items, not {}",
                other
            ))),
        }
    }

    /// Only a struct whose fields are all numbers, bools and structs of them can be shared.
    fn shareable_struct(&self, record: &Type) -> Result<(), TypeError> {
        self.shareable_inside(record, 0)
    }

    fn shareable_inside(&self, record: &Type, depth: usize) -> Result<(), TypeError> {
        if depth > 64 {
            return Err(TypeError::Custom("A shared struct can't hold itself".to_string()));
        }
        let Type::Record { fields, row: None } = self.env.resolve(record) else {
            return Err(TypeError::Custom(format!(
                "Only a struct can be shared this way, not {}",
                self.env.resolve(record)
            )));
        };
        let mut names: Vec<_> = fields.keys().collect();
        names.sort();
        for name in names {
            let ty = self.env.resolve(&fields[name]);
            match ty {
                Type::Int | Type::Float | Type::Bool => {}
                Type::Record { row: None, .. } => self.shareable_inside(&ty, depth + 1)?,
                ty => {
                    return Err(TypeError::Custom(format!(
                        "A shared struct holds Int, Float, Bool and struct fields, but '{}' is {}",
                        name, ty
                    )));
                }
            }
        }
        Ok(())
    }

    fn freshen_type(&mut self, ty: &Type, substitutions: &mut HashMap<TypeVarId, Type>) -> Type {
        match ty {
            Type::Var(var) => substitutions
                .entry(*var)
                .or_insert_with(|| self.env.fresh_var())
                .clone(),
            Type::Array(inner) => Type::Array(Box::new(self.freshen_type(inner, substitutions))),
            Type::Shared(inner) => Type::Shared(Box::new(self.freshen_type(inner, substitutions))),
            Type::SharedStruct(inner) => {
                Type::SharedStruct(Box::new(self.freshen_type(inner, substitutions)))
            }
            Type::Tuple(items) => Type::Tuple(
                items
                    .iter()
                    .map(|item| self.freshen_type(item, substitutions))
                    .collect(),
            ),
            Type::Fn { params, ret } => Type::Fn {
                params: params
                    .iter()
                    .map(|param| self.freshen_type(param, substitutions))
                    .collect(),
                ret: Box::new(self.freshen_type(ret, substitutions)),
            },
            Type::Record { fields, row } => Type::Record {
                fields: fields
                    .iter()
                    .map(|(name, ty)| (name.clone(), self.freshen_type(ty, substitutions)))
                    .collect(),
                row: *row,
            },
            Type::Variant { cases, row } => Type::Variant {
                cases: cases
                    .iter()
                    .map(|(name, payload)| {
                        (
                            name.clone(),
                            payload
                                .iter()
                                .map(|ty| self.freshen_type(ty, substitutions))
                                .collect(),
                        )
                    })
                    .collect(),
                row: *row,
            },
            other => other.clone(),
        }
    }

    fn enum_name_for_value(&self, value: ValueId, ty: &Type) -> Option<String> {
        if let Some(SsaOp::MakeEnum { enum_name, .. }) = self.val_ops.get(&value) {
            return Some(enum_name.clone());
        }

        let Type::Variant { cases, row: None } = ty else {
            return None;
        };

        let mut matches = self.env.enum_defs.iter().filter_map(|(name, def)| {
            (def.variants.len() == cases.len()
                && def.variants.iter().all(|variant| {
                    cases
                        .get(&variant.name)
                        .is_some_and(|payload| payload.len() == variant.payload.len())
                }))
            .then(|| name.clone())
        });
        let name = matches.next()?;
        matches.next().is_none().then_some(name)
    }

    pub fn resolve_internal_attrs_based_off_type(
        &mut self,
        base_ty: &Type,
        field: &str,
    ) -> Option<Type> {
        match base_ty {
            Type::String => match field {
                "format" => Some(Type::Fn {
                    params: vec![Type::String],
                    ret: Box::new(Type::String),
                }),
                "to_string" => Some(Type::Fn {
                    params: vec![],
                    ret: Box::new(Type::String),
                }),
                "trim" | "trim_start" | "trim_end" | "lstrip" | "rstrip" => Some(Type::Fn {
                    params: vec![],
                    ret: Box::new(Type::String),
                }),
                "replace" => Some(Type::Fn {
                    params: vec![Type::String, Type::String],
                    ret: Box::new(Type::String),
                }),
                "split" => Some(Type::Fn {
                    params: vec![Type::String],
                    ret: Box::new(Type::Array(Box::new(Type::String))),
                }),
                "slice" => Some(Type::Fn {
                    params: vec![Type::Int, Type::Int],
                    ret: Box::new(Type::String),
                }),
                "starts_with" | "startswith" | "ends_with" | "endswith" | "contains" => {
                    Some(Type::Fn {
                        params: vec![Type::String],
                        ret: Box::new(Type::Bool),
                    })
                }
                "index_of" => Some(Type::Fn {
                    params: vec![Type::String],
                    ret: Box::new(Type::Int),
                }),
                "repeat" => Some(Type::Fn {
                    params: vec![Type::Int],
                    ret: Box::new(Type::String),
                }),
                "char_at" => Some(Type::Fn {
                    params: vec![Type::Int],
                    ret: Box::new(Type::String),
                }),
                "to_int" => Some(Type::Fn {
                    params: vec![],
                    ret: Box::new(result_type(Type::Int, Type::String)),
                }),
                "length" => Some(Type::Int),
                _ => None,
            },
            Type::Array(inner) => match field {
                "length" => Some(Type::Int),
                "push" => Some(Type::Fn {
                    params: vec![*inner.clone()],
                    ret: Box::new(Type::Unit),
                }),
                "pop" => Some(Type::Fn {
                    params: vec![],
                    ret: Box::new(option_type(*inner.clone())),
                }),
                "get" => Some(Type::Fn {
                    params: vec![Type::Int],
                    ret: Box::new(result_type(*inner.clone(), Type::String)),
                }),
                _ => None,
            },
            Type::Shared(inner) => match field {
                "length" => Some(Type::Int),
                "add" => Some(Type::Fn {
                    params: vec![Type::Int, *inner.clone()],
                    ret: inner.clone(),
                }),
                "swap_if" => Some(Type::Fn {
                    params: vec![Type::Int, *inner.clone(), *inner.clone()],
                    ret: Box::new(Type::Bool),
                }),
                "get" => Some(Type::Fn {
                    params: vec![Type::Int],
                    ret: Box::new(result_type(*inner.clone(), Type::String)),
                }),
                _ => None,
            },
            Type::IntArray => match field {
                "length" => Some(Type::Int),
                "push" => Some(Type::Fn {
                    params: vec![Type::Int],
                    ret: Box::new(Type::Unit),
                }),
                "pop" => Some(Type::Fn {
                    params: vec![],
                    ret: Box::new(option_type(Type::Int)),
                }),
                "get" => Some(Type::Fn {
                    params: vec![Type::Int],
                    ret: Box::new(result_type(Type::Int, Type::String)),
                }),
                _ => None,
            },
            Type::FloatArray => match field {
                "length" => Some(Type::Int),
                "push" => Some(Type::Fn {
                    params: vec![Type::Float],
                    ret: Box::new(Type::Unit),
                }),
                "pop" => Some(Type::Fn {
                    params: vec![],
                    ret: Box::new(option_type(Type::Float)),
                }),
                "get" => Some(Type::Fn {
                    params: vec![Type::Int],
                    ret: Box::new(result_type(Type::Float, Type::String)),
                }),
                _ => None,
            },
            Type::Int | Type::Bool | Type::Float => match field {
                "format" => Some(Type::Fn {
                    params: vec![Type::String],
                    ret: Box::new(Type::String),
                }),
                "to_string" => Some(Type::Fn {
                    params: vec![],
                    ret: Box::new(Type::String),
                }),
                "div" if matches!(base_ty, Type::Int) => Some(Type::Fn {
                    params: vec![Type::Int],
                    ret: Box::new(result_type(Type::Int, Type::String)),
                }),
                "is_nan" | "is_infinite" if matches!(base_ty, Type::Float) => Some(Type::Bool),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn register_module_declarations(&mut self, module: &crate::syntax::cst::Module) {
        use crate::syntax::cst::{Decl, Item};
        for item in &module.items {
            if let Item::Decl(Decl::Enum(def)) = item {
                self.env.enum_defs.insert(def.name.clone(), def.clone());
            }
            if let Item::Decl(Decl::Struct(s)) = item {
                let mut fields = HashMap::new();
                let mut param_types = Vec::new();
                let mut ordered_fields = Vec::new();
                for f in &s.fields {
                    let ty = self.env.type_from_ann(&f.type_ann);
                    fields.insert(f.name.clone(), ty.clone());
                    param_types.push(ty);
                    ordered_fields.push((f.name.clone(), self.env.type_from_ann(&f.type_ann)));
                }
                self.struct_fields.insert(s.name.clone(), ordered_fields);
                for item in &module.items {
                    let Item::Decl(Decl::Impl(impl_def)) = item else {
                        continue;
                    };
                    if impl_def.target_type.get_compiled_name() != s.name {
                        continue;
                    }
                    for method in &impl_def.methods {
                        let params = method
                            .params
                            .iter()
                            .map(|param| {
                                param
                                    .type_ann
                                    .as_ref()
                                    .map(|ann| self.env.type_from_ann(ann))
                                    .unwrap_or_else(|| self.env.fresh_var())
                            })
                            .collect();
                        let ret = method
                            .ret_type
                            .as_ref()
                            .map(|ann| self.env.type_from_ann(ann))
                            .unwrap_or_else(|| self.env.fresh_var());
                        fields.insert(
                            method.name.clone(),
                            Type::Fn {
                                params,
                                ret: Box::new(ret),
                            },
                        );
                    }
                }
                let struct_record = Type::Record {
                    fields,
                    row: None, // closed record for concrete nominal struct
                };
                self.env
                    .struct_types
                    .insert(s.name.clone(), struct_record.clone());
                let constructor_fn = Type::Fn {
                    params: param_types,
                    ret: Box::new(struct_record),
                };
                self.globals.insert(s.name.clone(), constructor_fn);
            }
        }

        for item in &module.items {
            let Item::Decl(Decl::Impl(impl_def)) = item else {
                continue;
            };
            let crate::syntax::cst::TypeAnn::Named {
                name: enum_name,
                args: target_args,
                ..
            } = &impl_def.target_type
            else {
                continue;
            };
            if !self.env.enum_defs.contains_key(enum_name.as_str()) {
                continue;
            }

            let enum_def = self.env.enum_defs[enum_name].clone();
            let mut generics: HashMap<String, Type> = enum_def
                .type_params
                .iter()
                .map(|param| (param.clone(), self.env.fresh_var()))
                .collect();
            for (param, arg) in enum_def.type_params.iter().zip(target_args) {
                if let crate::syntax::cst::TypeAnn::Named { name, args, .. } = arg {
                    if args.is_empty() {
                        if let Some(ty) = generics.get(param).cloned() {
                            generics.insert(name.clone(), ty);
                        }
                    }
                }
            }
            let receiver = self
                .env
                .type_from_ann_with_generics(&impl_def.target_type, &generics);
            let parent = match &impl_def.for_protocol {
                Some(protocol) => format!(
                    "{}.{}.#{}",
                    module.path.to_string_lossy(),
                    impl_def.target_type.get_compiled_name(),
                    protocol.get_compiled_name()
                ),
                None => format!(
                    "{}.{}",
                    module.path.to_string_lossy(),
                    impl_def.target_type.get_compiled_name()
                ),
            };

            for method in &impl_def.methods {
                let mut method_generics = generics.clone();
                for param in &method.type_params {
                    method_generics.insert(param.clone(), self.env.fresh_var());
                }
                let params: Vec<Type> = method
                    .params
                    .iter()
                    .filter(|param| param.name != "self")
                    .map(|param| {
                        param
                            .type_ann
                            .as_ref()
                            .map(|ann| self.env.type_from_ann_with_generics(ann, &method_generics))
                            .unwrap_or_else(|| self.env.fresh_var())
                    })
                    .collect();
                let ret = method
                    .ret_type
                    .as_ref()
                    .map(|ann| self.env.type_from_ann_with_generics(ann, &method_generics))
                    .unwrap_or_else(|| self.env.fresh_var());
                let signature = Type::Fn {
                    params,
                    ret: Box::new(ret),
                };
                let compiled_name = format!("{}.{}", parent, method.name);
                self.enum_method_receivers
                    .insert(compiled_name, receiver.clone());
                self.enum_methods
                    .entry(enum_name.clone())
                    .or_default()
                    .insert(
                        method.name.clone(),
                        EnumMethod {
                            receiver: receiver.clone(),
                            signature,
                        },
                    );
            }
        }
    }

    pub fn register_program_declarations(
        &mut self,
        resolved: &crate::sema::ResolvedProgram,
        module: &crate::syntax::cst::Module,
    ) {
        self.register_module_declarations(module);
        for imp in &resolved.imported_modules {
            self.register_module_declarations(imp);
        }
    }

    pub fn infer_function(
        &mut self,
        func: &SsaFunction,
    ) -> Result<HashMap<ValueId, Type>, TypeError> {
        self.val_types.clear();
        self.val_ops.clear();
        self.active_this_type = self
            .enum_method_receivers
            .get(&func.name)
            .cloned()
            .map(|receiver| self.freshen_type(&receiver, &mut HashMap::new()));

        // 1. Assign type variables to all SSA values
        for val in &func.values {
            let tv = self.env.fresh_var();
            self.val_types.insert(val.id, tv);
        }

        let implicit_receiver_type = match func.name.as_str() {
            "__ionvm.prelude.Int.#ToString.to_string" => Some(Type::Int),
            "__ionvm.prelude.Float.#ToString.to_string" => Some(Type::Float),
            "__ionvm.prelude.Bool.#ToString.to_string" => Some(Type::Bool),
            "__ionvm.prelude.String.#ToString.to_string" => Some(Type::String),
            _ => None,
        };
        if let Some(receiver_type) = implicit_receiver_type {
            for value in &func.values {
                if value.name.as_deref() == Some("self") {
                    self.env.unify(&self.val_types[&value.id], &receiver_type)?;
                }
            }
        }

        // 2. Bind parameter type annotations and connect with global function signature
        if let Some(Type::Fn {
            params: sig_params,
            ret: sig_ret,
        }) = self.globals.get(&func.name).cloned()
        {
            for (i, (_, val_id, _)) in func.params.iter().enumerate() {
                if let Some(sig_param_ty) = sig_params.get(i) {
                    let val_ty = self.val_types[val_id].clone();
                    self.env.unify(&val_ty, sig_param_ty)?;
                }
            }
            if let Some(ret_ann) = &func.ret_type {
                let ret_ty = self.env.type_from_ann(ret_ann);
                self.env.unify(&sig_ret, &ret_ty)?;
            }
        } else {
            for (_, val_id, type_ann) in &func.params {
                if let Some(ann) = type_ann {
                    let ty = self.env.type_from_ann(ann);
                    let val_ty = self.val_types[val_id].clone();
                    self.env.unify(&val_ty, &ty)?;
                }
            }
        }

        // Bind types for known constants
        for (&val_id, lit) in &func.const_values {
            let lit_ty = match lit {
                LitVal::Int(_) => Type::Int,
                LitVal::Float(_) => Type::Float,
                LitVal::String(_) => Type::String,
                LitVal::Bool(_) => Type::Bool,
                LitVal::Unit => Type::Unit,
                LitVal::Nil => Type::Nil,
            };
            if let Some(val_ty) = self.val_types.get(&val_id).cloned() {
                self.env.unify(&val_ty, &lit_ty)?;
            }
        }

        // 3. Walk basic blocks and generate constraints
        for bb in &func.blocks {
            // Phis
            for phi in &bb.phis {
                let dst_ty = self.val_types[&phi.dst].clone();
                for (_, incoming_val) in &phi.incoming {
                    let inc_ty = self.val_types[incoming_val].clone();
                    self.env.unify(&dst_ty, &inc_ty)?;
                }
            }

            // Instructions
            for inst in &bb.instructions {
                if let Err(e) = self.infer_instruction(inst) {
                    self.error_span.get_or_insert(inst.span);
                    return Err(e);
                }
            }

            // Terminator
            let term_span = match &bb.terminator {
                SsaTerminator::Return(_, span) => *span,
                SsaTerminator::Branch { span, .. } | SsaTerminator::Match { span, .. } => *span,
                _ => Default::default(),
            };
            let term_result = (|| -> Result<(), TypeError> {
            match &bb.terminator {
                SsaTerminator::Return(Some(val), _) => {
                    let val_ty = self.val_types[val].clone();
                    if let Some(ann) = &func.ret_type {
                        let ret_ty = self.env.type_from_ann(ann);
                        self.env.unify(&val_ty, &ret_ty)?;
                    }
                }
                SsaTerminator::Branch { cond, .. } => {
                    let cond_ty = self.val_types[cond].clone();
                    self.env.unify(&cond_ty, &Type::Bool)?;
                }
                SsaTerminator::Match { target, arms, selective, .. } => {
                    let target_ty = self.val_types[target].clone();
                    for arm in arms {
                        // A message can be anything: each arm says what it takes.
                        let ty = if *selective { self.env.fresh_var() } else { target_ty.clone() };
                        self.infer_pattern(&arm.pattern, &ty, &arm.bindings)?;
                    }
                }
                _ => {}
            }
            Ok(())
            })();
            if let Err(e) = term_result {
                self.error_span.get_or_insert(term_span);
                return Err(e);
            }
        }

        // The arms of a `catch` must cover every case of the error type, or have a catch-all arm.
        for bb in &func.blocks {
            let SsaTerminator::Match { target, arms, exhaustive: true, .. } = &bb.terminator else {
                continue;
            };
            let target_ty = self.env.resolve(&self.val_types[target]);
            let catch_all = |pat: &PatternNode| matches!(pat, PatternNode::Wildcard(_) | PatternNode::Bind(..));
            if arms.iter().any(|arm| catch_all(&arm.pattern)) {
                continue;
            }
            let missing: Vec<String> = match &target_ty {
                Type::Variant { cases, row: None } => {
                    let mut missing: Vec<String> = cases
                        .keys()
                        .filter(|case| {
                            !arms.iter().any(|arm| {
                                matches!(&arm.pattern, PatternNode::EnumVariant { name, args, .. }
                                    if name.strip_prefix(':').unwrap_or(name) == case.as_str()
                                        && args.iter().all(catch_all))
                            })
                        })
                        .map(|case| format!(":{case}"))
                        .collect();
                    missing.sort();
                    missing
                }
                _ => Vec::new(),
            };
            if !matches!(&target_ty, Type::Variant { row: None, .. }) || !missing.is_empty() {
                let what = if missing.is_empty() {
                    String::new()
                } else {
                    format!(" (missing {})", missing.join(", "))
                };
                return Err(TypeError::Custom(format!(
                    "In '{}', 'catch' does not cover every error of type '{}'{}; add a '_' arm",
                    func.name, target_ty, what
                )));
            }
        }

        // 4. Resolve final types and update global function signature
        if let Some(sig) = self.globals.get(&func.name).cloned() {
            let resolved_sig = self.env.resolve(&sig);
            self.globals.insert(func.name.clone(), resolved_sig);
        }

        let mut resolved = HashMap::new();
        for (v, t) in &self.val_types {
            resolved.insert(*v, self.env.resolve(t));
        }

        Ok(resolved)
    }

    pub fn infer_program(
        &mut self,
        ssa: &SsaProgram,
    ) -> Result<HashMap<String, HashMap<ValueId, Type>>, TypeError> {
        // Phase 1: create function signature variables for all functions
        for func in &ssa.functions {
            let param_types: Vec<Type> = func
                .params
                .iter()
                .map(|(_, _, ann)| {
                    if let Some(a) = ann {
                        self.env.type_from_ann(a)
                    } else {
                        self.env.fresh_var()
                    }
                })
                .collect();
            let ret_type = if let Some(ann) = &func.ret_type {
                self.env.type_from_ann(ann)
            } else {
                self.env.fresh_var()
            };
            self.globals.insert(
                func.name.clone(),
                Type::Fn {
                    params: param_types,
                    ret: Box::new(ret_type),
                },
            );
        }

        // Phase 2: infer each function body, propagating constraints across callers
        let mut result = HashMap::new();
        for func in &ssa.functions {
            let val_map = self.infer_function(func)?;
            for inst in func.blocks.iter().flat_map(|block| &block.instructions) {
                let SsaOp::Call { callee, args } = &inst.op else { continue };
                let shares = matches!(self.val_ops.get(callee), Some(SsaOp::GlobalRef(name)) if name == "share");
                let known = args.first().and_then(|array| val_map.get(array)).is_some_and(|ty| {
                    matches!(ty, Type::IntArray | Type::FloatArray | Type::Record { row: None, .. })
                        || matches!(ty, Type::Array(item) if item.is_numeric() || **item == Type::Bool)
                });
                if shares && !known {
                    return Err(TypeError::Custom(format!(
                        "In '{}', 'share' can't tell if the array holds Int, Float or Bool: give it a type",
                        func.name
                    )));
                }
            }
            result.insert(func.name.clone(), val_map);
        }

        Ok(result)
    }

    fn infer_instruction(&mut self, inst: &SsaInst) -> Result<(), TypeError> {
        if let Some(d) = inst.dst {
            self.val_ops.insert(d, inst.op.clone());
        }
        let dst_ty = inst.dst.map(|d| self.val_types[&d].clone());

        match &inst.op {
            SsaOp::Const(lit) => {
                if let Some(dst) = dst_ty {
                    let lit_ty = match lit {
                        LitVal::Int(_) => Type::Int,
                        LitVal::Float(_) => Type::Float,
                        LitVal::String(_) => Type::String,
                        LitVal::Bool(_) => Type::Bool,
                        LitVal::Unit => Type::Unit,
                        LitVal::Nil => Type::Nil,
                    };
                    self.env.unify(&dst, &lit_ty)?;
                }
            }
            SsaOp::Binary(op, l, r) => {
                if let Some(dst) = dst_ty {
                    let l_ty = self.val_types[l].clone();
                    let r_ty = self.val_types[r].clone();

                    match op {
                        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                            self.env.unify(&l_ty, &r_ty)?;
                            self.env.unify(&dst, &l_ty)?;
                        }
                        BinOp::Eq
                        | BinOp::NotEq
                        | BinOp::Lt
                        | BinOp::LtEq
                        | BinOp::Gt
                        | BinOp::GtEq => {
                            self.env.unify(&l_ty, &r_ty)?;
                            self.env.unify(&dst, &Type::Bool)?;
                        }
                        BinOp::And | BinOp::Or => {
                            self.env.unify(&l_ty, &Type::Bool)?;
                            self.env.unify(&r_ty, &Type::Bool)?;
                            self.env.unify(&dst, &Type::Bool)?;
                        }
                    }
                }
            }
            SsaOp::Unary(op, operand) => {
                if let Some(dst) = dst_ty {
                    let op_ty = self.val_types[operand].clone();
                    match op {
                        UnaryOp::Neg => {
                            self.env.unify(&dst, &op_ty)?;
                        }
                        UnaryOp::Not => {
                            self.env.unify(&op_ty, &Type::Bool)?;
                            self.env.unify(&dst, &Type::Bool)?;
                        }
                    }
                }
            }
            SsaOp::ArrayLit(items) => {
                if let Some(dst) = dst_ty {
                    if items.is_empty() {
                        let elem_ty = self.env.fresh_var();
                        self.env.unify(&dst, &Type::Array(Box::new(elem_ty)))?;
                    } else {
                        let first_ty = self.env.resolve(&self.val_types[&items[0]]);
                        let all_same = items.iter().all(|item| {
                            let resolved = self.env.resolve(&self.val_types[item]);
                            resolved == first_ty
                        });

                        if all_same && first_ty == Type::Int {
                            self.env.unify(&dst, &Type::IntArray)?;
                        } else if all_same && first_ty == Type::Float {
                            self.env.unify(&dst, &Type::FloatArray)?;
                        } else if all_same {
                            self.env.unify(&dst, &Type::Array(Box::new(first_ty)))?;
                        } else {
                            // Mixed array (e.g. [1, 2, 3.0, 4]): remains a normal mixed array!
                            // Not a FloatArray, not an IntArray!
                            let elem_ty = self.env.fresh_var();
                            self.env.unify(&dst, &Type::Array(Box::new(elem_ty)))?;
                        }
                    }
                }
            }
            SsaOp::TupleLit(items) => {
                if let Some(dst) = dst_ty {
                    let item_types: Vec<Type> =
                        items.iter().map(|i| self.val_types[i].clone()).collect();
                    self.env.unify(&dst, &Type::Tuple(item_types))?;
                }
            }
            SsaOp::RecordLit(fields) => {
                if let Some(dst) = dst_ty {
                    let mut record_fields = HashMap::new();
                    for (k, v) in fields {
                        let v_ty = self.val_types[v].clone();
                        record_fields.insert(k.clone(), v_ty);
                    }
                    self.env.unify(
                        &dst,
                        &Type::Record {
                            fields: record_fields,
                            row: None,
                        },
                    )?;
                }
            }
            SsaOp::NewObject {
                name, fields, args, ..
            } => {
                if fields.len() != args.len() {
                    return Err(TypeError::ArityMismatch {
                        name: "struct constructor".to_string(),
                        expected: fields.len(),
                        found: args.len(),
                    });
                }
                let declared_record = self.globals.get(name).and_then(|ty| match ty {
                    Type::Fn { ret, .. } => match ret.as_ref() {
                        Type::Record { fields, .. } => Some(fields.clone()),
                        _ => None,
                    },
                    _ => None,
                });
                let mut record_fields = declared_record.unwrap_or_default();
                for ((field_name, field_ann), arg) in fields.iter().zip(args) {
                    let expected = self.env.type_from_ann(field_ann);
                    let actual = self.val_types[arg].clone();
                    self.env.unify(&actual, &expected)?;
                    if !record_fields.contains_key(field_name) {
                        record_fields.insert(field_name.clone(), expected);
                    }
                }
                if let Some(dst) = dst_ty {
                    self.env.unify(
                        &dst,
                        &Type::Record {
                            fields: record_fields,
                            row: None,
                        },
                    )?;
                }
            }
            SsaOp::Index { base, index } => {
                if let Some(dst) = dst_ty {
                    let idx_ty = self.val_types[index].clone();
                    self.env.unify(&idx_ty, &Type::Int)?;

                    let base_ty = self.val_types[base].clone();
                    let resolved_base = self.env.resolve(&base_ty);

                    match resolved_base {
                        Type::IntArray => {
                            self.env.unify(&dst, &Type::Int)?;
                        }
                        Type::FloatArray => {
                            self.env.unify(&dst, &Type::Float)?;
                        }
                        Type::Array(inner) | Type::Shared(inner) => {
                            self.env.unify(&dst, &inner)?;
                        }
                        _ => {
                            // Duck typing: base is ArrayLike
                            let elem_ty = self.env.fresh_var();
                            self.env
                                .unify(&base_ty, &Type::Array(Box::new(elem_ty.clone())))?;
                            self.env.unify(&dst, &elem_ty)?;
                        }
                    }
                }
            }
            SsaOp::FieldAccess { base, field } => {
                if let Some(dst) = dst_ty {
                    let base_ty = self.val_types[base].clone();
                    let resolved_base = self.env.resolve(&base_ty);
                    let enum_method = self
                        .enum_name_for_value(*base, &resolved_base)
                        .and_then(|name| self.enum_methods.get(&name))
                        .and_then(|methods| methods.get(field))
                        .cloned();
                    if let Type::SharedStruct(inner) = &resolved_base {
                        let field_ty = match self.env.resolve(inner) {
                            Type::Record { fields, .. } => fields.get(field).cloned(),
                            _ => None,
                        };
                        let ty = match (field_ty.map(|ty| self.env.resolve(&ty)), field.as_str()) {
                            // A struct inside is shared with it.
                            (Some(record @ Type::Record { .. }), _) => Type::SharedStruct(Box::new(record)),
                            (Some(ty), _) => ty,
                            // `p.add("x", 1)` and `p.swap_if("x", old, new)` name the field; the VM
                            // checks it and the numbers' types.
                            (None, "add") => {
                                let n = self.env.fresh_var();
                                Type::Fn { params: vec![Type::String, n.clone()], ret: Box::new(n) }
                            }
                            (None, "swap_if") => {
                                let item = self.env.fresh_var();
                                Type::Fn {
                                    params: vec![Type::String, item.clone(), item],
                                    ret: Box::new(Type::Bool),
                                }
                            }
                            (None, _) => {
                                return Err(TypeError::Custom(format!(
                                    "{} has no field '{}'",
                                    resolved_base, field
                                )));
                            }
                        };
                        self.env.unify(&dst, &ty)?;
                    } else if let Some(method) = enum_method {
                        let mut substitutions = HashMap::new();
                        let receiver = self.freshen_type(&method.receiver, &mut substitutions);
                        let signature = self.freshen_type(&method.signature, &mut substitutions);
                        self.env.unify(&base_ty, &receiver)?;
                        self.env.unify(&dst, &signature)?;
                    } else if let Some(attr_ty) =
                        self.resolve_internal_attrs_based_off_type(&resolved_base, field)
                    {
                        self.env.unify(&dst, &attr_ty)?;
                    } else {
                        let row = self.env.fresh_row();
                        let mut fields = HashMap::new();
                        fields.insert(field.clone(), dst);
                        // Duck typing: base has field
                        self.env.unify(
                            &base_ty,
                            &Type::Record {
                                fields,
                                row: Some(row),
                            },
                        )?;
                    }
                }
            }
            SsaOp::StoreField { base, field, val } => {
                let base_ty = self.val_types[base].clone();
                let val_ty = self.val_types[val].clone();
                if let Type::SharedStruct(inner) = self.env.resolve(&base_ty) {
                    let mut fields = HashMap::new();
                    fields.insert(field.clone(), val_ty);
                    let row = Some(self.env.fresh_row());
                    self.env.unify(&inner, &Type::Record { fields, row })?;
                    return Ok(());
                }
                let row = self.env.fresh_row();
                let mut fields = HashMap::new();
                fields.insert(field.clone(), val_ty);
                self.env.unify(
                    &base_ty,
                    &Type::Record {
                        fields,
                        row: Some(row),
                    },
                )?;
            }
            SsaOp::BuildString(_) => {
                if let Some(dst) = dst_ty {
                    self.env.unify(&dst, &Type::String)?;
                }
            }
            SsaOp::FormatValue { val, spec } => {
                if let Some(spec) = spec {
                    let spec_ty = self.val_types[spec].clone();
                    self.env.unify(&spec_ty, &Type::String)?;
                }
                if let Some(dst) = dst_ty {
                    self.env.unify(&dst, &Type::String)?;
                }
                let _ = val;
            }
            SsaOp::Spawn { callee, args } => {
                let callee_ty = self.val_types[callee].clone();
                let arg_types: Vec<Type> = args.iter().map(|a| self.val_types[a].clone()).collect();
                let ret_ty = self.env.fresh_var();
                let fn_ty = Type::Fn {
                    params: arg_types,
                    ret: Box::new(ret_ty),
                };
                self.env.unify(&callee_ty, &fn_ty)?;
                if let Some(dst) = dst_ty {
                    self.env.unify(&dst, &Type::Int)?;
                }
            }
            SsaOp::Send { receiver, .. } => {
                let r_ty = self.val_types[receiver].clone();
                self.env.unify(&r_ty, &Type::Int)?;
                if let Some(dst) = dst_ty {
                    self.env.unify(&dst, &Type::Unit)?;
                }
            }
            SsaOp::Receive | SsaOp::RecvPeek => {}
            SsaOp::RecvStart | SsaOp::RecvNext | SsaOp::RecvTake => {}
            SsaOp::RecvHas => {
                if let Some(dst) = dst_ty {
                    self.env.unify(&dst, &Type::Bool)?;
                }
            }
            SsaOp::RecvWait(after) => {
                if let Some(after) = after {
                    let after_ty = self.val_types[after].clone();
                    self.env.unify(&after_ty, &Type::Int)?;
                }
                if let Some(dst) = dst_ty {
                    self.env.unify(&dst, &Type::Bool)?;
                }
            }
            SsaOp::This => {
                if let (Some(dst), Some(this_ty)) = (dst_ty, self.active_this_type.clone()) {
                    self.env.unify(&dst, &this_ty)?;
                }
            }
            SsaOp::Call { callee, args } => {
                let builtin = if let Some(SsaOp::GlobalRef(name)) = self.val_ops.get(callee) {
                    crate::builtins::Builtins::get(name)
                } else {
                    None
                };

                let share_struct = |this: &Self, value: &ValueId| {
                    matches!(this.env.resolve(&this.val_types[value]), Type::Record { row: None, .. })
                };
                if let (Some("share"), [value]) = (builtin.map(|builtin| builtin.name), &args[..])
                    && share_struct(self, value)
                {
                    let record = self.val_types[value].clone();
                    self.shareable_struct(&record)?;
                    if let Some(dst) = dst_ty {
                        self.env.unify(&dst, &Type::SharedStruct(Box::new(record)))?;
                    }
                } else if let (Some("share"), [array]) = (builtin.map(|builtin| builtin.name), &args[..]) {
                    let item = self.env.fresh_var();
                    let array = self.val_types[array].clone();
                    self.env.unify(&array, &Type::Array(Box::new(item.clone())))?;
                    self.shareable(&item)?;
                    if let Some(dst) = dst_ty {
                        self.env.unify(&dst, &Type::Shared(Box::new(item)))?;
                    }
                } else if let Some(builtin) = builtin {
                    if !builtin.is_variadic {
                        if args.len() != builtin.param_types.len() {
                            return Err(TypeError::ArityMismatch {
                                name: builtin.name.to_string(),
                                expected: builtin.param_types.len(),
                                found: args.len(),
                            });
                        }
                        for (arg, expected_ty) in args.iter().zip(builtin.param_types.iter()) {
                            let arg_ty = self.val_types[arg].clone();
                            self.env.unify(&arg_ty, expected_ty)?;
                        }
                    }
                    if let Some(dst) = dst_ty {
                        let ret_ty = self.freshen_type(&builtin.ret_type, &mut HashMap::new());
                        self.env.unify(&dst, &ret_ty)?;
                    }
                } else if let Some(dst) = dst_ty {
                    let callee_ty = self.val_types[callee].clone();
                    let arg_types: Vec<Type> =
                        args.iter().map(|a| self.val_types[a].clone()).collect();
                    let fn_ty = Type::Fn {
                        params: arg_types,
                        ret: Box::new(dst),
                    };
                    self.env.unify(&callee_ty, &fn_ty)?;
                }
            }
            SsaOp::Atom(tag) => {
                if let Some(dst) = dst_ty {
                    let row = self.env.fresh_row();
                    let mut cases = HashMap::new();
                    cases.insert(tag.clone(), vec![]);
                    self.env.unify(
                        &dst,
                        &Type::Variant {
                            cases,
                            row: Some(row),
                        },
                    )?;
                }
            }
            SsaOp::MakeEnum {
                enum_name,
                variant_name,
                args,
            } => {
                let enum_def =
                    self.env.enum_defs.get(enum_name).cloned().ok_or_else(|| {
                        TypeError::Custom(format!("Unknown enum '{}'", enum_name))
                    })?;
                let variant = enum_def
                    .variants
                    .iter()
                    .find(|variant| variant.name == *variant_name)
                    .ok_or_else(|| {
                        TypeError::Custom(format!(
                            "Unknown variant '{}' in enum '{}'",
                            variant_name, enum_name
                        ))
                    })?;
                if args.len() != variant.payload.len() {
                    return Err(TypeError::ArityMismatch {
                        name: format!("{}::{}", enum_name, variant_name),
                        expected: variant.payload.len(),
                        found: args.len(),
                    });
                }
                let generics: HashMap<_, _> = enum_def
                    .type_params
                    .iter()
                    .map(|param| (param.clone(), self.env.fresh_var()))
                    .collect();
                let payload_types: Vec<_> = variant
                    .payload
                    .iter()
                    .map(|payload| self.env.type_from_ann_with_generics(payload, &generics))
                    .collect();
                for (arg, expected) in args.iter().zip(&payload_types) {
                    self.env.unify(&self.val_types[arg], expected)?;
                }
                if let Some(dst) = dst_ty {
                    let mut cases = HashMap::new();
                    cases.insert(variant_name.clone(), payload_types);
                    let row = self.env.fresh_row();
                    self.env.unify(
                        &dst,
                        &Type::Variant {
                            cases,
                            row: Some(row),
                        },
                    )?;
                }
            }
            SsaOp::GlobalRef(name) => {
                if let Some(dst) = dst_ty {
                    if let Some(builtin) = crate::builtins::Builtins::get(name) {
                        if !builtin.is_variadic {
                            let ret_ty = if let Type::Var(_) = &builtin.ret_type {
                                self.env.fresh_var()
                            } else {
                                builtin.ret_type.clone()
                            };
                            let fn_ty = Type::Fn {
                                params: builtin.param_types.clone(),
                                ret: Box::new(ret_ty),
                            };
                            self.env.unify(&dst, &fn_ty)?;
                        }
                    } else if let Some(global_ty) = self.globals.get(name).cloned() {
                        self.env.unify(&dst, &global_ty)?;
                    }
                }
            }
            SsaOp::QualifiedGlobal(path) => {
                if let Some(dst) = dst_ty {
                    let fn_name = crate::codegen::emitter::resolve_qualified_name(path);
                    if let Some(builtin) = crate::builtins::Builtins::get(&fn_name) {
                        if !builtin.is_variadic {
                            let ret_ty = if let Type::Var(_) = &builtin.ret_type {
                                self.env.fresh_var()
                            } else {
                                builtin.ret_type.clone()
                            };
                            let fn_ty = Type::Fn {
                                params: builtin.param_types.clone(),
                                ret: Box::new(ret_ty),
                            };
                            self.env.unify(&dst, &fn_ty)?;
                        }
                    } else if let Some(global_ty) = self.globals.get(&fn_name).cloned() {
                        self.env.unify(&dst, &global_ty)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn infer_pattern(
        &mut self,
        pat: &PatternNode,
        target_ty: &Type,
        bindings: &[(String, ValueId)],
    ) -> Result<(), TypeError> {
        match pat {
            PatternNode::Literal(lit, _) => {
                let lit_ty = match lit {
                    LitVal::Int(_) => Type::Int,
                    LitVal::Float(_) => Type::Float,
                    LitVal::String(_) => Type::String,
                    LitVal::Bool(_) => Type::Bool,
                    LitVal::Unit => Type::Unit,
                    LitVal::Nil => Type::Nil,
                };
                self.env.unify(target_ty, &lit_ty)?;
            }
            PatternNode::Bind(name, _) => {
                if let Some((_, val_id)) = bindings.iter().find(|(n, _)| n == name) {
                    let val_ty = self.val_types[val_id].clone();
                    self.env.unify(target_ty, &val_ty)?;
                }
            }
            PatternNode::Tuple(pats, _) => {
                let pat_types: Vec<Type> = (0..pats.len()).map(|_| self.env.fresh_var()).collect();
                self.env.unify(target_ty, &Type::Tuple(pat_types.clone()))?;
                for (p, t) in pats.iter().zip(pat_types.iter()) {
                    self.infer_pattern(p, t, bindings)?;
                }
            }
            PatternNode::Struct { name, fields, .. } => {
                if let Some(name) = name {
                    if let Some(struct_fields) = self.struct_fields.get(name).cloned() {
                        let field_types: HashMap<_, _> = struct_fields.iter().cloned().collect();
                        self.env.unify(
                            target_ty,
                            &Type::Record {
                                fields: field_types.clone(),
                                row: None,
                            },
                        )?;
                        for field in fields {
                            match field {
                                StructPatternNode::KeyValue { key, value, .. } => {
                                    if let Some((_, field_ty)) =
                                        struct_fields.iter().find(|(n, _)| n == key)
                                    {
                                        self.infer_pattern(value, field_ty, bindings)?;
                                    } else {
                                        return Err(TypeError::Custom(format!(
                                            "Field '{}' not found in struct '{}'",
                                            key, name
                                        )));
                                    }
                                }
                                StructPatternNode::Shorthand { key, span } => {
                                    if let Some((_, field_ty)) =
                                        struct_fields.iter().find(|(n, _)| n == key)
                                    {
                                        self.infer_pattern(
                                            &PatternNode::Bind(key.clone(), span.clone()),
                                            field_ty,
                                            bindings,
                                        )?;
                                    } else {
                                        return Err(TypeError::Custom(format!(
                                            "Field '{}' not found in struct '{}'",
                                            key, name
                                        )));
                                    }
                                }
                            }
                        }
                    } else {
                        return Err(TypeError::Custom(format!("Unknown struct '{}'", name)));
                    }
                } else {
                    let mut rec_fields = HashMap::new();
                    for field in fields {
                        match field {
                            StructPatternNode::KeyValue { key, value, .. } => {
                                let field_ty = self.env.fresh_var();
                                self.infer_pattern(value, &field_ty, bindings)?;
                                rec_fields.insert(key.clone(), field_ty);
                            }
                            StructPatternNode::Shorthand { key, span } => {
                                let field_ty = self.env.fresh_var();
                                self.infer_pattern(
                                    &PatternNode::Bind(key.clone(), span.clone()),
                                    &field_ty,
                                    bindings,
                                )?;
                                rec_fields.insert(key.clone(), field_ty);
                            }
                        }
                    }
                    let row = self.env.fresh_row();
                    self.env.unify(
                        target_ty,
                        &Type::Record {
                            fields: rec_fields,
                            row: Some(row),
                        },
                    )?;
                }
            }
            PatternNode::EnumVariant { name, args, .. } => {
                if let Some(fields) = self.struct_fields.get(name).cloned() {
                    if args.len() != fields.len() {
                        return Err(TypeError::ArityMismatch {
                            name: name.clone(),
                            expected: fields.len(),
                            found: args.len(),
                        });
                    }
                    let row = self.env.fresh_row();
                    let field_types: HashMap<_, _> = fields.iter().cloned().collect();
                    self.env.unify(
                        target_ty,
                        &Type::Record {
                            fields: field_types,
                            row: Some(row),
                        },
                    )?;
                    for (arg_pat, (_, field_ty)) in args.iter().zip(fields.iter()) {
                        self.infer_pattern(arg_pat, field_ty, bindings)?;
                    }
                } else {
                    let raw_name = name.strip_prefix(':').unwrap_or(name);
                    let row = self.env.fresh_row();
                    let arg_types: Vec<Type> =
                        (0..args.len()).map(|_| self.env.fresh_var()).collect();
                    let mut cases = HashMap::new();
                    cases.insert(raw_name.to_string(), arg_types.clone());

                    self.env.unify(
                        target_ty,
                        &Type::Variant {
                            cases,
                            row: Some(row),
                        },
                    )?;
                    for (arg_pat, t) in args.iter().zip(arg_types.iter()) {
                        self.infer_pattern(arg_pat, t, bindings)?;
                    }
                }
            }
            // ── IntRange and FloatRange Resolution in Patterns ────────────────
            PatternNode::Range {
                start,
                end,
                inclusive: _,
                ..
            } => {
                let is_float = match (start, end) {
                    (Some(s), _) => matches!(
                        s.as_ref(),
                        crate::syntax::cst::Expr::Literal(LitVal::Float(_), _)
                    ),
                    (_, Some(e)) => matches!(
                        e.as_ref(),
                        crate::syntax::cst::Expr::Literal(LitVal::Float(_), _)
                    ),
                    _ => false,
                };

                if is_float {
                    self.env.unify(target_ty, &Type::Float)?;
                } else {
                    self.env.unify(target_ty, &Type::Int)?;
                }
            }
            // ── IntArray, FloatArray, and Array Resolution in Patterns ────────
            PatternNode::Array { segments, .. } => {
                let elem_ty = self.env.fresh_var();

                // Check target type
                let resolved_target = self.env.resolve(target_ty);
                let is_int_arr = resolved_target == Type::IntArray;
                let is_float_arr = resolved_target == Type::FloatArray;

                if is_int_arr {
                    self.env.unify(&elem_ty, &Type::Int)?;
                } else if is_float_arr {
                    self.env.unify(&elem_ty, &Type::Float)?;
                } else {
                    self.env
                        .unify(target_ty, &Type::Array(Box::new(elem_ty.clone())))?;
                }

                for seg in segments {
                    match seg {
                        PatternSegment::Element(p) => {
                            self.infer_pattern(p, &elem_ty, bindings)?;
                        }
                        PatternSegment::BindList(name, _) => {
                            if let Some((_, val_id)) = bindings.iter().find(|(n, _)| n == name) {
                                let slice_ty = self.val_types[val_id].clone();
                                if is_int_arr {
                                    self.env.unify(&slice_ty, &Type::IntArray)?;
                                } else if is_float_arr {
                                    self.env.unify(&slice_ty, &Type::FloatArray)?;
                                } else {
                                    self.env.unify(&slice_ty, target_ty)?;
                                }
                            }
                        }
                        PatternSegment::WildcardList(_) => {}
                    }
                }
            }
            PatternNode::Wildcard(_) => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::build_ssa_program;
    use crate::sema::resolve;
    use crate::syntax::parse;

    #[test]
    fn test_infer_int_array_specialization() {
        let src = r#"
        fn test(): {
            let arr = [10, 20, 30];
            return arr[0];
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = TypeInferrer::new();
        let types = inferrer
            .infer_function(&ssa.functions[0])
            .expect("inferred");

        // The array literal must resolve to Type::IntArray!
        let has_int_array = types.values().any(|t| *t == Type::IntArray);
        assert!(
            has_int_array,
            "Array [10, 20, 30] must infer as specialized Type::IntArray!"
        );
    }

    #[test]
    fn test_infer_float_array_specialization() {
        let src = r#"
        fn test(): {
            let arr = [1.5, 2.5, 3.5];
            return arr[1];
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = TypeInferrer::new();
        let types = inferrer
            .infer_function(&ssa.functions[0])
            .expect("inferred");

        // The float array literal must resolve to Type::FloatArray!
        let has_float_array = types.values().any(|t| *t == Type::FloatArray);
        assert!(
            has_float_array,
            "Array [1.5, 2.5, 3.5] must infer as specialized Type::FloatArray!"
        );
    }

    #[test]
    fn test_infer_returning_from_both_if_branches() {
        let src = r#"
        fn process_data(tag: String, count: Int) -> String:
            let prefix = "[RESULT]"
            if count > 0:
                return prefix + tag + ": active"
            else:
                return prefix + tag + ": inactive"
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = TypeInferrer::new();
        inferrer
            .infer_function(&ssa.functions[0])
            .expect("inferred return type from both branches");

        let merge = ssa.functions[0]
            .blocks
            .iter()
            .find(|block| block.label == "if_merge")
            .expect("if merge block");
        assert!(matches!(merge.terminator, SsaTerminator::Unreachable(_)));
        assert!(
            !ssa.functions[0]
                .blocks
                .iter()
                .any(|block| matches!(block.terminator, SsaTerminator::Return(None, _)))
        );
    }

    #[test]
    fn test_infer_duck_typing_row_polymorphic_record() {
        let src = r#"
        fn get_x(p): {
            return p.x;
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = TypeInferrer::new();
        let types = inferrer
            .infer_function(&ssa.functions[0])
            .expect("inferred");

        // Parameter p must have an open record type with field x!
        let p_val = ssa.functions[0].params[0].1;
        let p_ty = &types[&p_val];
        match p_ty {
            Type::Record { fields, row } => {
                assert!(fields.contains_key("x"));
                assert!(
                    row.is_some(),
                    "Row variable must be present for duck typing!"
                );
            }
            other => panic!("Expected row polymorphic Record type, got {:?}", other),
        }
    }

    #[test]
    fn test_enum_protocol_method_is_used_for_field_access() {
        let src = r#"
        enum Shape:
            Circle(Float)

        impl ToString for Shape:
            fn to_string(self: Shape) -> String:
                return "circle"

        fn main() -> String:
            let shape = :Circle(3.5)
            return shape.to_string()
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);
        let mut inferrer = TypeInferrer::new();
        inferrer.register_program_declarations(&resolved, &module);

        inferrer
            .infer_program(&ssa)
            .expect("enum protocol method should type-check");
    }

    #[test]
    fn test_infer_range_and_array_decomposition_patterns() {
        let src = r#"
        fn check_num(n): {
            match n: {
                1..10 => 100,
                _ => 0,
            }
        }

        fn check_arr(arr: IntArray): {
            match arr: {
                [..a | b] => b,
                _ => 0,
            }
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);

        let mut inferrer1 = TypeInferrer::new();
        let types1 = inferrer1
            .infer_function(&ssa.functions[0])
            .expect("inferred");
        // Parameter n must infer to Type::Int because of 1..10 range!
        let n_val = ssa.functions[0].params[0].1;
        assert_eq!(types1[&n_val], Type::Int);

        let mut inferrer2 = TypeInferrer::new();
        let types2 = inferrer2
            .infer_function(&ssa.functions[1])
            .expect("inferred");
        // Parameter arr is IntArray
        let arr_val = ssa.functions[1].params[0].1;
        assert_eq!(types2[&arr_val], Type::IntArray);
    }

    #[test]
    fn test_qualified_point_passed_through_duck_typing_function() {
        let src = r#"
        struct Point: {
            x: Int,
            y: Int,
        }

        fn get_x(p): {
            return p.x;
        }

        fn caller(): {
            let pt = Point(10, 20);
            return get_x(pt);
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);

        let mut inferrer = TypeInferrer::new();
        inferrer.register_module_declarations(&module);

        // Infer get_x
        let get_x_fn = ssa
            .functions
            .iter()
            .find(|f| f.name.ends_with(".get_x"))
            .unwrap();
        let types_get_x = inferrer.infer_function(get_x_fn).expect("inferred get_x");
        let p_param = get_x_fn.params[0].1;
        match &types_get_x[&p_param] {
            Type::Record { fields, row } => {
                assert!(fields.contains_key("x"));
                assert!(row.is_some());
            }
            other => panic!("expected record, got {:?}", other),
        }

        // Register get_x in inferrer globals
        let p_ty = types_get_x[&p_param].clone();
        let ret_ty = types_get_x[&get_x_fn.blocks[0].instructions[0].dst.unwrap()].clone();
        inferrer.globals.insert(
            get_x_fn.name.clone(),
            Type::Fn {
                params: vec![p_ty],
                ret: Box::new(ret_ty),
            },
        );

        // Infer caller passing concrete Point
        let caller_fn = ssa
            .functions
            .iter()
            .find(|f| f.name.ends_with(".caller"))
            .unwrap();
        let caller_types = inferrer
            .infer_function(caller_fn)
            .expect("inferred caller with Point");
        assert!(caller_types.values().any(|t| *t == Type::Int));
    }

    #[test]
    fn test_missing_field_rejected_at_compile_time() {
        let src = r#"
        struct Color: {
            r: Int,
            g: Int,
            b: Int,
        }

        fn get_x(p): {
            return p.x;
        }

        fn caller(): {
            let col = Color(255, 0, 0);
            return get_x(col);
        }
        "#;
        let module = parse(src).expect("parsed");
        let resolved = resolve(&module).expect("resolved");
        let ssa = build_ssa_program(&resolved, &module);

        let mut inferrer = TypeInferrer::new();
        inferrer.register_module_declarations(&module);

        let get_x_fn = ssa
            .functions
            .iter()
            .find(|f| f.name.ends_with(".get_x"))
            .unwrap();
        let types_get_x = inferrer.infer_function(get_x_fn).expect("inferred get_x");
        let p_param = get_x_fn.params[0].1;
        let p_ty = types_get_x[&p_param].clone();
        let ret_ty = types_get_x[&get_x_fn.blocks[0].instructions[0].dst.unwrap()].clone();
        inferrer.globals.insert(
            get_x_fn.name.clone(),
            Type::Fn {
                params: vec![p_ty],
                ret: Box::new(ret_ty),
            },
        );

        let caller_fn = ssa
            .functions
            .iter()
            .find(|f| f.name.ends_with(".caller"))
            .unwrap();
        let res = inferrer.infer_function(caller_fn);
        assert!(
            res.is_err(),
            "Passing Color (missing field x) must fail type checking!"
        );
        match res.unwrap_err() {
            TypeError::MissingField { field, .. } => assert_eq!(field, "x"),
            other => panic!("expected MissingField, got {:?}", other),
        }
    }

    #[test]
    fn test_struct_type_annotations_preserve_impl_methods() {
        let src = r#"
        struct Point:
            x: Int

        impl Point:
            fn origin() -> Point:
                return Point(0)

            fn describe() -> String:
                return "Point(${self.x})"

        impl ToString for Point:
            fn to_string() -> String:
                return self.describe()

        fn main() -> String:
            let point: Point = Point.origin()
            return point.to_string()
        "#;
        let bytecode = crate::compile(src).expect("struct type annotation retains methods");
        let mut vm = vmm::vm::IonVM::new(bytecode).expect("initialize VM");
        vm.run().expect("run VM");
        assert_eq!(
            vm.entrypoint_return(),
            Some(vmm::lang::types::Value::String("Point(0)".to_string()))
        );
    }
}
