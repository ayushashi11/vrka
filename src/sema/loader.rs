use crate::syntax::cst::Module;
use crate::syntax::parse_with_path;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct ModuleLoader {
    search_paths: Vec<PathBuf>,
}

impl ModuleLoader {
    pub fn new(current_file_dir: Option<PathBuf>) -> Self {
        Self::with_mesh_path(current_file_dir, std::env::var("MESH_PATH").ok().as_deref())
    }

    /// Construct a ModuleLoader with an explicit MESH_PATH override (e.g. for testing or CLI flags)
    pub fn with_mesh_path(current_file_dir: Option<PathBuf>, mesh_path_env: Option<&str>) -> Self {
        let mut search_paths = Vec::new();
        if let Some(dir) = current_file_dir {
            search_paths.push(dir);
        }
        if let Some(mesh_path) = mesh_path_env {
            for p in mesh_path.split(':') {
                if !p.is_empty() {
                    search_paths.push(PathBuf::from(p));
                }
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            search_paths.push(cwd);
        }

        Self { search_paths }
    }

    /// Resolve an import written in `importer`: the importing file's own directory comes first,
    /// then the loader's search paths (the entry file's directory, `MESH_PATH`, the cwd).
    pub fn resolve_path_from(&self, importer: &Path, target: &str) -> Option<PathBuf> {
        if target != "__ionvm.prelude" {
            let dir = importer
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .and_then(|dir| fs::canonicalize(dir).ok());
            if let Some(dir) = dir {
                if let Some(found) = Self::probe(&dir, target) {
                    return Some(found);
                }
            }
        }
        self.resolve_path(target)
    }

    /// Resolve module identifier or path string to a canonical file path
    pub fn resolve_path(&self, target: &str) -> Option<PathBuf> {
        if target == "__ionvm.prelude" {
            return Some(PathBuf::from("__ionvm.prelude"));
        }
        let p = Path::new(target);
        if p.is_absolute() && p.exists() {
            return fs::canonicalize(p).ok();
        }

        for base in &self.search_paths {
            if let Some(found) = Self::probe(base, target) {
                return Some(found);
            }
        }

        None
    }

    /// Look for `target` below `base`: the exact path, `.mesh`, `.ion`, `mod.mesh`, `mod.ion`.
    fn probe(base: &Path, target: &str) -> Option<PathBuf> {
        let candidate = base.join(target);
        if candidate.is_file() {
            return fs::canonicalize(&candidate).ok();
        }
        let candidate_mesh = base.join(format!("{}.mesh", target));
        if candidate_mesh.is_file() {
            return fs::canonicalize(&candidate_mesh).ok();
        }
        let candidate_ion = base.join(format!("{}.ion", target));
        if candidate_ion.is_file() {
            return fs::canonicalize(&candidate_ion).ok();
        }
        let mod_mesh = candidate.join("mod.mesh");
        if mod_mesh.is_file() {
            return fs::canonicalize(&mod_mesh).ok();
        }
        let mod_ion = candidate.join("mod.ion");
        if mod_ion.is_file() {
            return fs::canonicalize(&mod_ion).ok();
        }
        None
    }

    /// Load and parse a module from resolved path
    pub fn load_file(&self, path: &Path) -> Result<(Module, PathBuf), String> {
        if path == Path::new("__ionvm.prelude") {
            let module = parse_with_path(crate::PRELUDE_SOURCE, PathBuf::from("__ionvm.prelude"))
                .map_err(|e| format!("Parse error in prelude: {}", e))?;
            return Ok((module, PathBuf::from("__ionvm.prelude")));
        }

        let canonical = fs::canonicalize(path)
            .map_err(|e| format!("Cannot find path '{}': {}", path.display(), e))?;
        let source = fs::read_to_string(&canonical)
            .map_err(|e| format!("Failed to read '{}': {}", canonical.display(), e))?;
        let module = parse_with_path(&source, canonical.clone())
            .map_err(|e| format!("Parse error in '{}': {}", canonical.display(), e))?;

        Ok((module, canonical))
    }
}
