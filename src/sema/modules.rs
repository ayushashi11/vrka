//! The module graph: every module is loaded once (cache keyed by canonical path), import cycles
//! are found with an import stack, and every module gets its own scope. Identifier resolution in
//! module `M` consults only `M`'s scope: its own definitions, what it imported, and (at the
//! lowest priority) the prelude.

use super::error::SemaError;
use super::loader::ModuleLoader;
use crate::syntax::cst::*;
use crate::syntax::token::Span;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const PRELUDE_PATH: &str = "__ionvm.prelude";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefKind {
    Fn,
    Struct,
    Enum,
    Protocol,
    Const,
}

impl DefKind {
    fn is_type(self) -> bool {
        matches!(self, DefKind::Struct | DefKind::Enum | DefKind::Protocol)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum VariantPathError {
    NotInScope(String),
    NotEnum(String),
    NoVariant(String),
    NoEnumHas(String),
    Ambiguous(Vec<String>),
}

/// `(Red:Blue)` reads as the variant `Red:Blue`; a record key needs a space.
const RECORD_HINT: &str = " (for a record key, put a space after the colon: `(Red: value)`)";

impl VariantPathError {
    pub fn message(&self, variant: &str) -> String {
        match self {
            VariantPathError::NotInScope(name) => {
                format!("'{}' is not an enum or a module in scope{}", name, RECORD_HINT)
            }
            VariantPathError::NotEnum(name) => {
                format!("'{}' is not an enum{}", name, RECORD_HINT)
            }
            VariantPathError::NoVariant(name) => {
                format!("Enum '{}' has no variant '{}'", name, variant)
            }
            VariantPathError::NoEnumHas(ns) => {
                format!("No enum in '{}' has the variant '{}'", ns, variant)
            }
            VariantPathError::Ambiguous(candidates) => format!(
                "Variant '{}' is ambiguous: {}; write one of these",
                variant,
                candidates.join(", ")
            ),
        }
    }
}

/// A top-level definition of some module.
#[derive(Debug, Clone)]
pub struct Def {
    pub kind: DefKind,
    /// The name as written in the defining module.
    pub name: String,
    pub module: usize,
    /// The name in the emitted bytecode (`<module path>.<name>`).
    pub compiled: String,
    /// The name the type checker and emitter know a type by. It is the plain name unless another
    /// module defines a type with the same name; then it is the compiled name.
    pub canonical: String,
    pub span: Span,
    /// Variant names, for enums.
    pub variants: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum ImportKind {
    /// A namespace of the compiler (`std.io`); see `ScopeManager::namespaces`.
    Std(Vec<String>),
    /// The prelude, which every module imports implicitly.
    Prelude,
    File {
        dep: usize,
        default_name: String,
        binding: ImportBinding,
    },
}

#[derive(Debug, Clone)]
pub struct ImportEntry {
    pub kind: ImportKind,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct ModNode {
    pub module: Module,
    pub is_prelude: bool,
    pub imports: Vec<ImportEntry>,
    /// Own definitions by name.
    pub own: HashMap<String, usize>,
}

/// What one module can see.
#[derive(Debug, Clone, Default)]
pub struct ModScope {
    /// Visible definitions: prelude < named imports < own definitions.
    pub names: HashMap<String, usize>,
    /// Module namespaces: alias -> module.
    pub namespaces: HashMap<String, usize>,
    pub std_imports: Vec<Vec<String>>,
}

#[derive(Debug)]
pub struct ModuleGraph {
    /// Dependencies come before the modules that import them; the entry module is last.
    pub nodes: Vec<ModNode>,
    pub defs: Vec<Def>,
    pub scopes: Vec<ModScope>,
    pub entry: usize,
    pub prelude: Option<usize>,
    cache: HashMap<PathBuf, usize>,
    start_filename: String,
}

struct BuildCx<'a> {
    loader: &'a ModuleLoader,
    std_namespaces: &'a HashMap<String, Vec<String>>,
    stack: Vec<PathBuf>,
}

fn default_namespace_name(target: &ImportTarget) -> String {
    match target {
        ImportTarget::Ident(name) => name.clone(),
        ImportTarget::Dotted(parts) => parts.last().cloned().unwrap_or_default(),
        ImportTarget::Path(path) => {
            let p = Path::new(path);
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(path);
            if stem == "mod" {
                p.parent()
                    .and_then(|d| d.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or(stem)
                    .to_string()
            } else {
                stem.to_string()
            }
        }
    }
}

impl ModuleGraph {
    pub fn build(
        entry: &Module,
        loader: &ModuleLoader,
        implicit_prelude: bool,
        std_namespaces: &HashMap<String, Vec<String>>,
    ) -> Result<Self, SemaError> {
        let mut graph = ModuleGraph {
            nodes: Vec::new(),
            defs: Vec::new(),
            scopes: Vec::new(),
            entry: 0,
            prelude: None,
            cache: HashMap::new(),
            start_filename: entry.path.to_string_lossy().to_string(),
        };
        let mut cx = BuildCx {
            loader,
            std_namespaces,
            stack: Vec::new(),
        };

        let explicit_prelude = entry.items.iter().any(|item| {
            matches!(item, Item::Decl(Decl::Import(imp))
                if matches!(&imp.target, ImportTarget::Path(p) | ImportTarget::Ident(p) if p == PRELUDE_PATH))
        });
        let span0 = Span::new(0, 0, 1, 1);
        if implicit_prelude || explicit_prelude {
            graph.load(&mut cx, PathBuf::from(PRELUDE_PATH), span0)?;
        }

        let entry_key = std::fs::canonicalize(&entry.path).unwrap_or_else(|_| entry.path.clone());
        cx.stack.push(entry_key);
        let entry_idx = graph.add_module(&mut cx, entry.clone(), true)?;
        cx.stack.pop();
        graph.entry = entry_idx;

        graph.assign_canonical_names();
        graph.build_scopes()?;
        Ok(graph)
    }

    fn load(&mut self, cx: &mut BuildCx, path: PathBuf, span: Span) -> Result<usize, SemaError> {
        if let Some(&idx) = self.cache.get(&path) {
            return Ok(idx);
        }
        if let Some(pos) = cx.stack.iter().position(|p| *p == path) {
            let chain: Vec<String> = cx.stack[pos..]
                .iter()
                .chain(std::iter::once(&path))
                .map(|p| p.display().to_string())
                .collect();
            return Err(SemaError::import_error(
                format!("Circular import: {}", chain.join(" -> ")),
                span,
            ));
        }
        let (module, canonical) = cx
            .loader
            .load_file(&path)
            .map_err(|e| SemaError::import_error(e, span))?;
        cx.stack.push(canonical.clone());
        let idx = self.add_module(cx, module, false);
        cx.stack.pop();
        let idx = idx?;
        self.cache.insert(canonical, idx);
        Ok(idx)
    }

    fn add_module(
        &mut self,
        cx: &mut BuildCx,
        module: Module,
        is_entry: bool,
    ) -> Result<usize, SemaError> {
        let is_prelude = module.path == Path::new(PRELUDE_PATH);

        // Load the dependencies first, so they get lower indices.
        let mut imports = Vec::new();
        for item in &module.items {
            let Item::Decl(Decl::Import(imp)) = item else {
                continue;
            };
            let kind = match &imp.target {
                ImportTarget::Path(p) | ImportTarget::Ident(p) if p == PRELUDE_PATH => {
                    ImportKind::Prelude
                }
                ImportTarget::Dotted(parts)
                    if cx.std_namespaces.contains_key(&parts.join(".")) =>
                {
                    ImportKind::Std(parts.clone())
                }
                target => {
                    let written = match target {
                        ImportTarget::Path(p) | ImportTarget::Ident(p) => p.clone(),
                        ImportTarget::Dotted(parts) => parts.join("/"),
                    };
                    match cx.loader.resolve_path_from(&module.path, &written) {
                        Some(path) => {
                            let dep = self.load(cx, path, imp.span)?;
                            ImportKind::File {
                                dep,
                                default_name: default_namespace_name(target),
                                binding: imp.binding.clone(),
                            }
                        }
                        None if matches!(target, ImportTarget::Ident(name) if cx.std_namespaces.contains_key(name)) =>
                        {
                            let ImportTarget::Ident(name) = target else {
                                unreachable!()
                            };
                            ImportKind::Std(vec![name.clone()])
                        }
                        None => {
                            return Err(SemaError::import_error(
                                format!("Cannot resolve module '{}'", written),
                                imp.span,
                            ));
                        }
                    }
                }
            };
            imports.push(ImportEntry {
                kind,
                span: imp.span,
            });
        }

        let idx = self.nodes.len();
        let module_path = module.path.to_string_lossy().to_string();
        let mut own: HashMap<String, usize> = HashMap::new();
        let add_def = |graph: &mut ModuleGraph,
                           own: &mut HashMap<String, usize>,
                           kind: DefKind,
                           name: &str,
                           compiled: String,
                           span: Span,
                           variants: Vec<String>|
         -> Result<(), SemaError> {
            if own.contains_key(name) {
                return Err(SemaError::duplicate(name, span));
            }
            graph.defs.push(Def {
                kind,
                name: name.to_string(),
                module: idx,
                canonical: compiled.clone(),
                compiled,
                span,
                variants,
            });
            own.insert(name.to_string(), graph.defs.len() - 1);
            Ok(())
        };
        for item in &module.items {
            match item {
                Item::Decl(Decl::Fn(f)) => {
                    if f.name == "main" && !is_entry {
                        continue;
                    }
                    let compiled = if f.name == "main" && module_path == self.start_filename {
                        "main".to_string()
                    } else {
                        format!("{}.{}", module_path, f.name)
                    };
                    add_def(self, &mut own, DefKind::Fn, &f.name, compiled, f.span, vec![])?;
                }
                Item::Decl(Decl::Struct(s)) => {
                    let compiled = format!("{}.{}", module_path, s.name);
                    add_def(self, &mut own, DefKind::Struct, &s.name, compiled, s.span, vec![])?;
                }
                Item::Decl(Decl::Enum(e)) => {
                    let compiled = format!("{}.{}", module_path, e.name);
                    let variants = e.variants.iter().map(|v| v.name.clone()).collect();
                    add_def(self, &mut own, DefKind::Enum, &e.name, compiled, e.span, variants)?;
                }
                Item::Decl(Decl::Protocol(p)) => {
                    add_def(self, &mut own, DefKind::Protocol, &p.name, p.name.clone(), p.span, vec![])?;
                }
                Item::Stmt(Stmt::Const {
                    name,
                    init,
                    span,
                    is_static,
                    ..
                }) => {
                    // A literal constant is inlined where it is used, so it can be named by its
                    // module; any other one is a runtime global with a plain name.
                    let compiled = if *is_static || matches!(init, Expr::Literal(..)) {
                        format!("{}.{}", module_path, name)
                    } else {
                        name.clone()
                    };
                    add_def(self, &mut own, DefKind::Const, name, compiled, *span, vec![])?;
                }
                _ => {}
            }
        }

        self.nodes.push(ModNode {
            module,
            is_prelude,
            imports,
            own,
        });
        if is_prelude {
            self.prelude = Some(idx);
        }
        Ok(idx)
    }

    /// A type keeps its plain name unless two modules define types with the same name.
    fn assign_canonical_names(&mut self) {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for def in self.defs.iter().filter(|d| d.kind.is_type()) {
            *counts.entry(def.name.clone()).or_default() += 1;
        }
        for i in 0..self.defs.len() {
            let def = &self.defs[i];
            if def.kind.is_type() && !self.nodes[def.module].is_prelude && counts[&def.name] > 1 {
                self.defs[i].canonical = self.defs[i].compiled.clone();
            } else if def.kind.is_type() {
                self.defs[i].canonical = self.defs[i].name.clone();
            }
        }
    }

    fn build_scopes(&mut self) -> Result<(), SemaError> {
        let mut scopes = Vec::with_capacity(self.nodes.len());
        for (idx, node) in self.nodes.iter().enumerate() {
            let scope = (|| -> Result<ModScope, SemaError> {
            let mut scope = ModScope::default();
            let mut direct: HashMap<String, usize> = HashMap::new();
            let clash = |name: &str, span: Span| {
                SemaError::import_error(
                    format!("'{}' is defined or imported more than once in this module", name),
                    span,
                )
            };
            for entry in &node.imports {
                match &entry.kind {
                    ImportKind::Std(parts) => scope.std_imports.push(parts.clone()),
                    ImportKind::Prelude => {}
                    ImportKind::File {
                        dep,
                        default_name,
                        binding,
                    } => match binding {
                        ImportBinding::Namespace { alias } => {
                            let name = alias.clone().unwrap_or_else(|| default_name.clone());
                            if node.own.contains_key(&name)
                                || direct.contains_key(&name)
                                || scope.namespaces.get(&name).is_some_and(|m| m != dep)
                            {
                                return Err(clash(&name, entry.span));
                            }
                            scope.namespaces.insert(name, *dep);
                        }
                        ImportBinding::Names(names) => {
                            for n in names {
                                let Some(&def) = self.nodes[*dep].own.get(&n.name) else {
                                    return Err(SemaError::import_error(
                                        format!(
                                            "Module '{}' has no definition '{}'",
                                            self.nodes[*dep].module.path.display(),
                                            n.name
                                        ),
                                        n.span,
                                    ));
                                };
                                let bound = n.alias.clone().unwrap_or_else(|| n.name.clone());
                                if node.own.contains_key(&bound)
                                    || scope.namespaces.contains_key(&bound)
                                    || direct.get(&bound).is_some_and(|d| *d != def)
                                {
                                    return Err(clash(&bound, n.span));
                                }
                                direct.insert(bound, def);
                            }
                        }
                    },
                }
            }

            if let Some(prelude) = self.prelude {
                if prelude != idx {
                    for (name, &def) in &self.nodes[prelude].own {
                        scope.names.insert(name.clone(), def);
                    }
                }
            }
            scope.names.extend(direct);
            scope
                .names
                .extend(node.own.iter().map(|(name, &def)| (name.clone(), def)));
            Ok(scope)
            })()
            .map_err(|e| {
                if idx == self.entry {
                    e
                } else {
                    e.in_file(node.module.path.display().to_string())
                }
            })?;
            scopes.push(scope);
        }
        self.scopes = scopes;
        Ok(())
    }

    pub fn def_of_own(&self, module: usize, name: &str) -> Option<&Def> {
        self.nodes[module].own.get(name).map(|&d| &self.defs[d])
    }

    /// Own definitions in source order.
    pub fn own_defs_in_order(&self, module: usize) -> Vec<&Def> {
        let mut defs: Vec<&Def> = self.nodes[module]
            .own
            .values()
            .map(|&d| &self.defs[d])
            .collect();
        defs.sort_by_key(|d| (d.span.start, d.span.line));
        defs
    }

    /// The enum, if any, that a bare `:Variant` in `module` means. Enums visible by name come
    /// first (own, then imported ones, then the prelude's); then enums of imported modules.
    pub fn bare_variant_enum(&self, module: usize, variant: &str) -> Option<&Def> {
        let scope = &self.scopes[module];
        let mut own_hit = None;
        let mut named: Vec<&Def> = Vec::new();
        for &def in scope.names.values() {
            let def = &self.defs[def];
            if def.kind == DefKind::Enum && def.variants.iter().any(|v| v == variant) {
                if def.module == module {
                    own_hit = Some(def);
                } else {
                    named.push(def);
                }
            }
        }
        if own_hit.is_some() {
            return own_hit;
        }
        named.sort_by_key(|d| (self.nodes[d.module].is_prelude, d.module, d.span.start));
        if let Some(def) = named.first() {
            return Some(def);
        }
        // The prelude's enums (`:ok`, `:some`, ...) still mean what they mean when a module
        // shadows their names.
        if let Some(prelude) = self.prelude {
            if prelude != module {
                if let Some(def) = self
                    .own_defs_in_order(prelude)
                    .into_iter()
                    .find(|d| d.kind == DefKind::Enum && d.variants.iter().any(|v| v == variant))
                {
                    return Some(def);
                }
            }
        }
        let mut via_namespace: Vec<&Def> = Vec::new();
        for &m in scope.namespaces.values() {
            for def in self.own_defs_in_order(m) {
                if def.kind == DefKind::Enum && def.variants.iter().any(|v| v == variant) {
                    via_namespace.push(def);
                }
            }
        }
        via_namespace.sort_by_key(|d| (d.module, d.span.start));
        via_namespace.into_iter().next()
    }

    /// `geo.Color:Red` (`path` = ["geo", "Color"]), `Color:Red` (["Color"]) and `geo.:Red`
    /// (["geo"]: the enum is not named) as seen from `module`.
    pub fn qualified_variant(
        &self,
        module: usize,
        path: &[&str],
        variant: &str,
    ) -> Result<&Def, VariantPathError> {
        let scope = &self.scopes[module];
        let has = |def: &Def| def.kind == DefKind::Enum && def.variants.iter().any(|v| v == variant);
        let check = |def: &Def| -> Result<&Def, VariantPathError> {
            if def.kind != DefKind::Enum {
                Err(VariantPathError::NotEnum(def.name.clone()))
            } else if has(def) {
                Ok(&self.defs[self.nodes[def.module].own[&def.name]])
            } else {
                Err(VariantPathError::NoVariant(def.name.clone()))
            }
        };
        if let Some(&target) = scope.namespaces.get(path[0]) {
            match path.len() {
                1 => {
                    let found: Vec<&Def> = self
                        .own_defs_in_order(target)
                        .into_iter()
                        .filter(|d| has(d))
                        .collect();
                    match found.as_slice() {
                        [] => Err(VariantPathError::NoEnumHas(path[0].to_string())),
                        [only] => Ok(*only),
                        many => Err(VariantPathError::Ambiguous(
                            many.iter()
                                .map(|d| format!("{}.{}:{}", path[0], d.name, variant))
                                .collect(),
                        )),
                    }
                }
                2 => match self.def_of_own(target, path[1]) {
                    Some(def) => check(def),
                    None => Err(VariantPathError::NotInScope(format!("{}.{}", path[0], path[1]))),
                },
                _ => Err(VariantPathError::NotInScope(path.join("."))),
            }
        } else if path.len() == 1 {
            match scope.names.get(path[0]) {
                Some(&def) => check(&self.defs[def]),
                None => Err(VariantPathError::NotInScope(path[0].to_string())),
            }
        } else {
            Err(VariantPathError::NotInScope(path.join(".")))
        }
    }

    // ── Canonical names in the CST ──────────────────────────────────────────

    /// A copy of every module in which the names of types (definitions, annotations, struct
    /// patterns) are their canonical names.
    pub fn renamed_modules(&self) -> Result<Vec<Module>, SemaError> {
        (0..self.nodes.len())
            .map(|idx| {
                let mut module = self.nodes[idx].module.clone();
                let mut renamer = Renamer {
                    graph: self,
                    module: idx,
                    generics: Vec::new(),
                    errors: Vec::new(),
                };
                renamer.module(&mut module);
                match renamer.errors.into_iter().next() {
                    None => Ok(module),
                    Some(e) if idx == self.entry => Err(e),
                    Some(e) => Err(e.in_file(self.nodes[idx].module.path.display().to_string())),
                }
            })
            .collect()
    }
}

struct Renamer<'g> {
    graph: &'g ModuleGraph,
    module: usize,
    generics: Vec<String>,
    errors: Vec<SemaError>,
}

impl Renamer<'_> {
    fn canonical_of(&self, name: &str) -> Option<String> {
        if let Some((ns, rest)) = name.split_once('.') {
            let module = *self.graph.scopes[self.module].namespaces.get(ns)?;
            let def = self.graph.def_of_own(module, rest)?;
            return def.kind.is_type().then(|| def.canonical.clone());
        }
        let def = &self.graph.defs[*self.graph.scopes[self.module].names.get(name)?];
        def.kind.is_type().then(|| def.canonical.clone())
    }

    fn with_generics<R>(&mut self, params: &[String], f: impl FnOnce(&mut Self) -> R) -> R {
        let depth = self.generics.len();
        self.generics.extend(params.iter().cloned());
        let result = f(self);
        self.generics.truncate(depth);
        result
    }

    fn module(&mut self, module: &mut Module) {
        for item in &mut module.items {
            match item {
                Item::Decl(decl) => self.decl(decl),
                Item::Stmt(stmt) => self.stmt(stmt),
            }
        }
    }

    fn own_canonical(&self, name: &str) -> String {
        self.graph
            .def_of_own(self.module, name)
            .map(|d| d.canonical.clone())
            .unwrap_or_else(|| name.to_string())
    }

    fn decl(&mut self, decl: &mut Decl) {
        match decl {
            Decl::Fn(f) => self.fn_def(f),
            Decl::Struct(s) => {
                s.name = self.own_canonical(&s.name);
                let params = s.type_params.clone();
                self.with_generics(&params, |r| {
                    for field in &mut s.fields {
                        r.ty(&mut field.type_ann);
                    }
                });
            }
            Decl::Enum(e) => {
                e.name = self.own_canonical(&e.name);
                let params = e.type_params.clone();
                self.with_generics(&params, |r| {
                    for variant in &mut e.variants {
                        for payload in &mut variant.payload {
                            r.ty(payload);
                        }
                    }
                });
            }
            Decl::Protocol(p) => {
                p.name = self.own_canonical(&p.name);
                let params = p.type_params.clone();
                self.with_generics(&params, |r| {
                    for property in &mut p.properties {
                        r.ty(&mut property.type_ann);
                    }
                    for sig in &mut p.methods {
                        let sig_params = sig.type_params.clone();
                        r.with_generics(&sig_params, |r| {
                            for param in &mut sig.params {
                                if let Some(t) = &mut param.type_ann {
                                    r.ty(t);
                                }
                            }
                            if let Some(t) = &mut sig.ret_type {
                                r.ty(t);
                            }
                        });
                    }
                });
            }
            Decl::Impl(i) => {
                // Arguments of the target name the impl's own type parameters.
                let mut params = Vec::new();
                if let TypeAnn::Named { name, args, .. } = &mut i.target_type {
                    if let Some(canonical) = self.canonical_of(name) {
                        *name = canonical;
                    }
                    for arg in args.iter() {
                        if let TypeAnn::Named { name, args, .. } = arg {
                            if args.is_empty() {
                                params.push(name.clone());
                            }
                        }
                    }
                }
                if let Some(protocol) = &mut i.for_protocol {
                    self.with_generics(&params, |r| r.ty(protocol));
                }
                self.with_generics(&params, |r| {
                    for method in &mut i.methods {
                        r.fn_def(method);
                    }
                });
            }
            Decl::Import(_) => {}
        }
    }

    fn fn_def(&mut self, f: &mut FnDef) {
        let params = f.type_params.clone();
        self.with_generics(&params, |r| {
            for param in &mut f.params {
                if let Some(t) = &mut param.type_ann {
                    r.ty(t);
                }
            }
            if let Some(t) = &mut f.ret_type {
                r.ty(t);
            }
            r.block(&mut f.body);
        });
    }

    fn ty(&mut self, ty: &mut TypeAnn) {
        match ty {
            TypeAnn::Named { name, args, .. } => {
                if !self.generics.iter().any(|g| g == name) {
                    if let Some(canonical) = self.canonical_of(name) {
                        *name = canonical;
                    }
                }
                for arg in args {
                    self.ty(arg);
                }
            }
            TypeAnn::Tuple(items, _) => {
                for item in items {
                    self.ty(item);
                }
            }
            TypeAnn::Fn { params, ret, .. } => {
                for param in params {
                    self.ty(param);
                }
                self.ty(ret);
            }
        }
    }

    fn block(&mut self, block: &mut Block) {
        for stmt in &mut block.stmts {
            self.stmt(stmt);
        }
        if let Some(tail) = &mut block.tail_expr {
            self.expr(tail);
        }
    }

    fn stmt(&mut self, stmt: &mut Stmt) {
        match stmt {
            Stmt::Let { type_ann, init, .. } | Stmt::Const { type_ann, init, .. } => {
                if let Some(t) = type_ann {
                    self.ty(t);
                }
                self.expr(init);
            }
            Stmt::Assign { target, val, .. } | Stmt::AugAssign { target, val, .. } => {
                self.expr(target);
                self.expr(val);
            }
            Stmt::While { cond, body, .. } => {
                self.expr(cond);
                self.block(body);
            }
            Stmt::Loop { body, .. } => self.block(body),
            Stmt::Return { val, .. } => {
                if let Some(v) = val {
                    self.expr(v);
                }
            }
            Stmt::Break(_) | Stmt::Continue(_) => {}
            Stmt::Expr(e) => self.expr(e),
        }
    }

    fn expr(&mut self, expr: &mut Expr) {
        match expr {
            Expr::Literal(..) | Expr::Ident(..) | Expr::Atom(..) | Expr::Receive(_) => {}
            Expr::MacroCall { args, .. } => {
                for a in args {
                    self.expr(a);
                }
            }
            Expr::InterpolatedString(parts, _) => {
                for part in parts {
                    if let StringPart::Expr(e) = part {
                        self.expr(e);
                    }
                }
            }
            Expr::Binary { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::Unary { operand, .. } => self.expr(operand),
            Expr::Call { callee, args, .. } | Expr::Spawn { callee, args, .. } => {
                self.expr(callee);
                for arg in args {
                    self.expr(arg);
                }
            }
            Expr::FieldAccess { base, .. } => self.expr(base),
            Expr::Index { base, index, .. } => {
                self.expr(base);
                self.expr(index);
            }
            Expr::ArrayLit(items, _) | Expr::TupleLit(items, _) => {
                for item in items {
                    self.expr(item);
                }
            }
            Expr::RecordLit(fields, _) => {
                for (_, e) in fields {
                    self.expr(e);
                }
            }
            Expr::Block(b) => self.block(b),
            Expr::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                self.expr(cond);
                self.block(then_branch);
                if let Some(b) = else_branch {
                    self.block(b);
                }
            }
            Expr::Match {
                target, arms, after, ..
            } => {
                self.expr(target);
                for arm in arms {
                    self.pattern(&mut arm.pattern);
                    self.expr(&mut arm.body);
                }
                if let Some(after) = after {
                    self.expr(&mut after.0);
                    self.expr(&mut after.1);
                }
            }
            Expr::Send {
                receiver, message, ..
            } => {
                self.expr(receiver);
                self.expr(message);
            }
            Expr::Lambda {
                params,
                ret_type,
                body,
                ..
            } => {
                for param in params {
                    if let Some(t) = &mut param.type_ann {
                        self.ty(t);
                    }
                }
                if let Some(t) = ret_type {
                    self.ty(t);
                }
                self.block(body);
            }
        }
    }

    fn pattern(&mut self, pat: &mut PatternNode) {
        match pat {
            PatternNode::Struct { name, fields, .. } => {
                if let Some(name) = name {
                    if let Some(canonical) = self.canonical_of(name) {
                        *name = canonical;
                    }
                }
                for field in fields {
                    if let StructPatternNode::KeyValue { value, .. } = field {
                        self.pattern(value);
                    }
                }
            }
            PatternNode::EnumVariant { name, args, span } => {
                // `geo.Color:Red`, `Color:Red`, `geo.:Red`: a variant through its enum or
                // namespace. It matches like `:Red`; where the enum is not given and several
                // enums have the variant, the scrutinee decides.
                if let Some((path, variant)) = name.split_once(':').filter(|(p, _)| !p.is_empty()) {
                    let segments: Vec<&str> =
                        path.split('.').filter(|s| !s.is_empty()).collect();
                    let variant = variant.to_string();
                    match self.graph.qualified_variant(self.module, &segments, &variant) {
                        Ok(_) | Err(VariantPathError::Ambiguous(_)) => {}
                        Err(e) => self
                            .errors
                            .push(SemaError::custom(e.message(&variant), *span)),
                    }
                    *name = format!(":{}", variant);
                } else if !name.starts_with(':') {
                    if let Some(&def) = self.graph.scopes[self.module].names.get(name.as_str()) {
                        let def = &self.graph.defs[def];
                        if def.kind == DefKind::Struct {
                            *name = def.canonical.clone();
                        }
                    }
                }
                for arg in args {
                    self.pattern(arg);
                }
            }
            PatternNode::Tuple(items, _) => {
                for item in items {
                    self.pattern(item);
                }
            }
            PatternNode::Array { segments, .. } => {
                for segment in segments {
                    if let PatternSegment::Element(p) = segment {
                        self.pattern(p);
                    }
                }
            }
            PatternNode::Range { start, end, .. } => {
                if let Some(e) = start {
                    self.expr(e);
                }
                if let Some(e) = end {
                    self.expr(e);
                }
            }
            PatternNode::Wildcard(_) | PatternNode::Literal(..) | PatternNode::Bind(..) => {}
        }
    }
}
