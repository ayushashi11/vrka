//! Regression tests for modules: one scope per module, namespaces, canonical type names.

use crate::compile_with_path;
use std::path::PathBuf;
use vmm::lang::types::Value;

/// Write `files` (relative path, source) into a fresh directory and compile `main.mesh` in it.
fn project(files: &[(&str, &str)]) -> (PathBuf, Result<vmm::bytecode::instruction::Bytecode, String>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "mesh_modules_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    for (name, source) in files {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, source).unwrap();
    }
    let main = dir.join("main.mesh");
    let source = std::fs::read_to_string(&main).unwrap();
    let result = compile_with_path(&source, Some(&main)).map_err(|e| e.to_string());
    (dir, result)
}

fn run_project(files: &[(&str, &str)]) -> Value {
    use vmm::vm::IonVM;
    let (dir, result) = project(files);
    let bytecode = result.unwrap_or_else(|e| panic!("does not compile: {}", e));
    let run = |engine: fn(vmm::bytecode::instruction::Bytecode) -> Result<IonVM, _>| {
        let mut vm = match engine(bytecode.clone()) {
            Ok(vm) => vm,
            Err(_) => panic!("vm init"),
        };
        vm.run().expect("vm run");
        vm.entrypoint_return().expect("main returns a value")
    };
    // The interpreter and native code must agree.
    let value = run(IonVM::new);
    assert_eq!(run(IonVM::new_native), value, "native code differs from the interpreter");
    let _ = std::fs::remove_dir_all(&dir);
    value
}

fn compile_error(files: &[(&str, &str)]) -> String {
    let (dir, result) = project(files);
    let _ = std::fs::remove_dir_all(&dir);
    match result {
        Ok(_) => panic!("expected a compile error"),
        Err(e) => e,
    }
}

#[test]
fn same_function_name_in_two_modules_is_reached_through_namespaces() {
    let value = run_project(&[
        ("a.mesh", "fn helper() -> Int:\n    return 1\n"),
        ("b.mesh", "fn helper() -> Int:\n    return 2\n"),
        (
            "main.mesh",
            "import \"a\"\nimport \"b\"\nfn main() -> Int:\n    return a.helper() * 10 + b.helper()\n",
        ),
    ]);
    assert_eq!(value, Value::Int(12));
}

#[test]
fn module_internal_calls_use_the_own_module() {
    let value = run_project(&[
        ("a2.mesh", "fn helper() -> Int:\n    return 1\nfn use_a() -> Int:\n    return helper()\n"),
        ("b2.mesh", "fn helper() -> Int:\n    return 2\nfn use_b() -> Int:\n    return helper()\n"),
        (
            "main.mesh",
            "import (use_a:) from \"a2\"\nimport (use_b:) from \"b2\"\nfn main() -> Int:\n    return use_a() * 10 + use_b()\n",
        ),
    ]);
    assert_eq!(value, Value::Int(12));
}

#[test]
fn private_helper_of_a_module_does_not_clash_with_main() {
    let value = run_project(&[
        ("m.mesh", "fn helper() -> Int:\n    return 100\nfn pub_fn() -> Int:\n    return helper()\n"),
        (
            "main.mesh",
            "fn helper() -> Int:\n    return 1\nimport \"m\"\nfn main() -> Int:\n    return m.pub_fn() + helper()\n",
        ),
    ]);
    assert_eq!(value, Value::Int(101));
}

#[test]
fn same_struct_name_in_two_modules() {
    let value = run_project(&[
        ("s1.mesh", "struct P:\n    x: Int\n"),
        ("s2.mesh", "struct P:\n    y: Int\n    z: Int\n"),
        (
            "main.mesh",
            "import \"s1\"\nimport \"s2\"\nfn main() -> Int:\n    let p = s1.P(7)\n    let q = s2.P(3, 4)\n    return p.x + q.z * 10\n",
        ),
    ]);
    assert_eq!(value, Value::Int(47));
}

const COLOR: &str = "enum Color:\n    Red\n    Green\nimpl Color:\n    fn who() -> Int:\n        return 1\n";
const SHADE: &str = "enum Shade:\n    Red\n    Blue\nimpl Shade:\n    fn who() -> Int:\n        return 2\n";

#[test]
fn shared_variant_names_dispatch_to_their_enum() {
    let value = run_project(&[
        ("a.mesh", COLOR),
        ("b.mesh", SHADE),
        (
            "main.mesh",
            "import \"a\"\nimport \"b\"\nfn main() -> Int:\n    let c = a.Color:Red\n    let s = b.Shade:Red\n    return c.who() * 10 + s.who()\n",
        ),
    ]);
    assert_eq!(value, Value::Int(12));
}

#[test]
fn shared_variant_names_match_in_arms() {
    let value = run_project(&[
        ("a.mesh", COLOR),
        ("b.mesh", SHADE),
        (
            "main.mesh",
            "import (Color:) from \"a\"\nimport (Shade:) from \"b\"\nfn color(c: Color) -> Int:\n    return match c:\n        :Red => 5\n        :Green => 6\nfn shade(s: Shade) -> Int:\n    return match s:\n        :Red => 7\n        :Blue => 8\nfn main() -> Int:\n    return color(Color:Green) * 100 + shade(Shade:Red)\n",
        ),
    ]);
    assert_eq!(value, Value::Int(607));
}

#[test]
fn user_enum_result_does_not_break_the_prelude() {
    let value = run_project(&[
        ("mod_result.mesh", "enum Result:\n    Good\n    Bad\n"),
        (
            "main.mesh",
            "import (Result:) from \"mod_result\"\nfn main() -> Int:\n    let r = :ok(5)\n    let own = Result:Good\n    return r.unwrap_or(0)\n",
        ),
    ]);
    assert_eq!(value, Value::Int(5));

    let value = run_project(&[(
        "main.mesh",
        "enum Result:\n    Good\n    Bad\nfn main() -> Int:\n    let r = :ok(6)\n    return r.unwrap_or(0)\n",
    )]);
    assert_eq!(value, Value::Int(6));
}

#[test]
fn user_function_named_like_a_builtin_shadows_it() {
    let value = run_project(&[(
        "main.mesh",
        "fn println(x: Int) -> Int:\n    return 99\nfn main() -> Int:\n    return println(1)\n",
    )]);
    assert_eq!(value, Value::Int(99));
}

#[test]
fn diamond_imports_load_the_shared_module_once() {
    let value = run_project(&[
        ("c.mesh", "fn shared() -> Int:\n    return 7\n"),
        ("a.mesh", "import \"c\"\nfn fa() -> Int:\n    return c.shared() + 1\n"),
        ("b.mesh", "import \"c\"\nfn fb() -> Int:\n    return c.shared() + 2\n"),
        (
            "main.mesh",
            "import \"a\"\nimport \"b\"\nimport \"c\"\nfn main() -> Int:\n    return a.fa() * 100 + b.fb() * 10 + c.shared()\n",
        ),
    ]);
    assert_eq!(value, Value::Int(800 + 90 + 7));
}

#[test]
fn import_cycle_reports_the_chain() {
    let error = compile_error(&[
        ("cy1.mesh", "import \"cy2\"\nfn f1() -> Int:\n    return 1\n"),
        ("cy2.mesh", "import \"cy1\"\nfn f2() -> Int:\n    return 2\n"),
        ("main.mesh", "import \"cy1\"\nfn main() -> Int:\n    return 0\n"),
    ]);
    assert!(error.contains("Circular import"), "{error}");
    let chain = error.split("Circular import:").nth(1).unwrap();
    let steps: Vec<&str> = chain.split("->").collect();
    assert_eq!(steps.len(), 3, "{error}");
    assert!(steps[0].contains("cy1.mesh") && steps[1].contains("cy2.mesh"), "{error}");
    assert!(steps[2].contains("cy1.mesh"), "{error}");
}

#[test]
fn import_of_the_entry_module_is_a_cycle() {
    let error = compile_error(&[
        ("other.mesh", "import \"main\"\nfn o() -> Int:\n    return 1\n"),
        ("main.mesh", "import \"other\"\nfn main() -> Int:\n    return 0\n"),
    ]);
    assert!(error.contains("Circular import"), "{error}");
}

#[test]
fn imports_are_relative_to_the_importing_file() {
    let value = run_project(&[
        ("sub/x.mesh", "import \"y\"\nfn fx() -> Int:\n    return y.fy() + 1\n"),
        ("sub/y.mesh", "fn fy() -> Int:\n    return 9\n"),
        ("main.mesh", "import \"sub/x\"\nfn main() -> Int:\n    return x.fx()\n"),
    ]);
    assert_eq!(value, Value::Int(10));
}

#[test]
fn imports_are_not_visible_to_importers() {
    let files = |main: &'static str| {
        vec![
            ("c.mesh", "fn shared() -> Int:\n    return 7\n"),
            ("a.mesh", "import \"c\"\nfn fa() -> Int:\n    return c.shared()\n"),
            ("main.mesh", main),
        ]
    };
    let error = compile_error(&files("import \"a\"\nfn main() -> Int:\n    return shared()\n"));
    assert!(error.contains("shared"), "{error}");
    let error = compile_error(&files("import \"a\"\nfn main() -> Int:\n    return c.shared()\n"));
    assert!(error.contains("c.shared") || error.contains("'c'"), "{error}");
}

#[test]
fn dotted_file_import_binds_the_last_name() {
    let foo = ("foo/bar.mesh", "fn barfn() -> Int:\n    return 5\nstruct Thing:\n    n: Int\n");
    let value = run_project(&[
        foo,
        (
            "main.mesh",
            "import foo.bar\nfn take(t: bar.Thing) -> Int:\n    return t.n\nfn main() -> Int:\n    return bar.barfn() + take(bar.Thing(3))\n",
        ),
    ]);
    assert_eq!(value, Value::Int(8));
    let value = run_project(&[
        foo,
        (
            "main.mesh",
            "import foo.bar as b\nimport (barfn: f) from \"foo/bar\"\nfn main() -> Int:\n    return b.barfn() * 10 + f()\n",
        ),
    ]);
    assert_eq!(value, Value::Int(55));
}

#[test]
fn std_namespaces_still_work() {
    let value = run_project(&[(
        "main.mesh",
        "import std.io\nfn main() -> Int:\n    io.println(\"hi\")\n    std.io.println(\"hi\")\n    return 3\n",
    )]);
    assert_eq!(value, Value::Int(3));
}

#[test]
fn duplicate_names_are_errors() {
    let a = ("a.mesh", "fn f() -> Int:\n    return 1\n");
    let b = ("b.mesh", "fn f() -> Int:\n    return 2\n");
    let error = compile_error(&[
        a,
        b,
        ("main.mesh", "import (f:) from \"a\"\nimport (f:) from \"b\"\nfn main() -> Int:\n    return f()\n"),
    ]);
    assert!(error.contains("'f'"), "{error}");
    let error = compile_error(&[
        a,
        ("main.mesh", "import (f:) from \"a\"\nfn f() -> Int:\n    return 3\nfn main() -> Int:\n    return f()\n"),
    ]);
    assert!(error.contains("'f'"), "{error}");
    let error = compile_error(&[
        a,
        ("main.mesh", "import \"a\"\nfn a() -> Int:\n    return 3\nfn main() -> Int:\n    return 0\n"),
    ]);
    assert!(error.contains("'a'"), "{error}");
}

#[test]
fn destructuring_import_binds_shorthand_and_renamed_names() {
    let value = run_project(&[
        ("maths.mesh", "fn sqrt(x: Int) -> Int:\n    return x - 1\nfn twice(x: Int) -> Int:\n    return x * 2\n"),
        (
            "main.mesh",
            "import (sqrt:, twice: dbl) from \"maths\"\nfn main() -> Int:\n    return sqrt(10) * 100 + dbl(4)\n",
        ),
        ("m2.mesh", "import (sqrt:) from \"maths\"\nfn main() -> Int:\n    return sqrt(3)\n"),
    ]);
    assert_eq!(value, Value::Int(908));
}

#[test]
fn destructuring_import_of_a_struct_enum_and_const() {
    let value = run_project(&[
        (
            "shapes.mesh",
            "const SIDES = 4\nstruct Vec2:\n    x: Int\n    y: Int\nenum Kind:\n    Round\n    Square\nimpl Kind:\n    fn sides() -> Int:\n        return 0\n",
        ),
        (
            "main.mesh",
            "import (Vec2: Vec, Kind:, SIDES:) from \"shapes\"\nfn norm(v: Vec) -> Int:\n    return v.x + v.y\nfn main() -> Int:\n    let k = Kind:Square\n    return norm(Vec(1, 2)) * 10 + SIDES + k.sides()\n",
        ),
    ]);
    assert_eq!(value, Value::Int(34));
}

#[test]
fn destructuring_import_of_a_missing_key_names_module_and_key() {
    let error = compile_error(&[
        ("maths.mesh", "fn sqrt(x: Int) -> Int:\n    return x\n"),
        ("main.mesh", "import (cbrt:) from \"maths\"\nfn main() -> Int:\n    return 0\n"),
    ]);
    assert!(error.contains("maths.mesh") && error.contains("cbrt"), "{error}");
}

#[test]
fn destructuring_import_accepts_only_names() {
    let error = compile_error(&[
        ("maths.mesh", "fn sqrt(x: Int) -> Int:\n    return x\n"),
        ("main.mesh", "import (sqrt: 3) from \"maths\"\nfn main() -> Int:\n    return 0\n"),
    ]);
    assert!(error.contains("names") || error.contains("Expected"), "{error}");
}

#[test]
fn constants_of_different_modules_do_not_clash() {
    let value = run_project(&[
        ("k1.mesh", "const LIMIT = 1\nfn get() -> Int:\n    return LIMIT\n"),
        ("k2.mesh", "const LIMIT = 2\nfn get() -> Int:\n    return LIMIT\n"),
        (
            "main.mesh",
            "import \"k1\"\nimport \"k2\"\nfn main() -> Int:\n    return k1.get() * 10 + k2.get() + k1.LIMIT * 100\n",
        ),
    ]);
    assert_eq!(value, Value::Int(112));
}

#[test]
fn from_takes_a_string_or_a_std_namespace() {
    let value = run_project(&[(
        "main.mesh",
        "import (println:) from std.io\nfn main() -> Int:\n    println(\"hi\")\n    return 2\n",
    )]);
    assert_eq!(value, Value::Int(2));
    let error = compile_error(&[
        ("maths.mesh", "fn sqrt(x: Int) -> Int:\n    return x\n"),
        ("main.mesh", "import (sqrt:) from maths\nfn main() -> Int:\n    return 0\n"),
    ]);
    assert!(error.contains("as a string"), "{error}");
}

const GEO_COLOR: &str = "enum Color:\n    Red\n    Circle(Int)\nimpl Color:\n    fn who() -> Int:\n        return 1\n";
const GEO_SHADE: &str = "enum Shade:\n    Red\n    Blue\n";

#[test]
fn qualified_variants_in_expressions_and_patterns() {
    let value = run_project(&[
        ("geo.mesh", GEO_COLOR),
        (
            "main.mesh",
            "import \"geo\"\nfn radius(c: geo.Color) -> Int:\n    return match c:\n        geo.Color:Circle(r) => r\n        geo.Color:Red => 1\nfn main() -> Int:\n    let c = geo.Color:Circle(5)\n    let r = geo.Color:Red\n    return radius(c) * 10 + radius(r)\n",
        ),
    ]);
    assert_eq!(value, Value::Int(51));
}

#[test]
fn enum_name_without_namespace_and_bare_atoms_still_work() {
    let value = run_project(&[
        ("geo.mesh", GEO_COLOR),
        (
            "main.mesh",
            "import (Color:) from \"geo\"\nfn radius(c: Color) -> Int:\n    return match c:\n        Color:Circle(r) => r\n        :Red => 1\nfn main() -> Int:\n    return radius(Color:Circle(4)) * 10 + radius(:Red)\n",
        ),
    ]);
    assert_eq!(value, Value::Int(41));
}

#[test]
fn two_modules_with_the_same_variant_name() {
    let value = run_project(&[
        ("a.mesh", COLOR),
        ("b.mesh", SHADE),
        (
            "main.mesh",
            "import \"a\"\nimport \"b\"\nfn main() -> Int:\n    let c = a.Color:Red\n    let s = b.Shade:Red\n    return c.who() * 10 + s.who()\n",
        ),
    ]);
    assert_eq!(value, Value::Int(12));
}

#[test]
fn namespace_variant_without_an_enum_name() {
    // Unique variant in the namespace: `geo.:Circle(5)`.
    let value = run_project(&[
        ("geo.mesh", GEO_COLOR),
        (
            "main.mesh",
            "import \"geo\"\nfn main() -> Int:\n    let c = geo.:Circle(5)\n    return match c:\n        geo.:Circle(r) => r\n        geo.:Red => 0\n",
        ),
    ]);
    assert_eq!(value, Value::Int(5));

    // Ambiguous with no type information: an error that lists the candidates.
    let error = compile_error(&[
        ("geo.mesh", &format!("{}{}", GEO_COLOR, GEO_SHADE)),
        ("main.mesh", "import \"geo\"\nfn main() -> Int:\n    let c = geo.:Red\n    return 0\n"),
    ]);
    assert!(error.contains("ambiguous") && error.contains("geo.Color:Red") && error.contains("geo.Shade:Red"), "{error}");

    // Ambiguous inside a match on a typed scrutinee: the scrutinee decides.
    let value = run_project(&[
        ("geo.mesh", &format!("{}{}", GEO_COLOR, GEO_SHADE)),
        (
            "main.mesh",
            "import \"geo\"\nfn pick(s: geo.Shade) -> Int:\n    return match s:\n        geo.:Red => 7\n        geo.:Blue => 8\nfn main() -> Int:\n    return pick(geo.Shade:Blue) * 10 + pick(geo.Shade:Red)\n",
        ),
    ]);
    assert_eq!(value, Value::Int(87));
}

#[test]
fn bad_qualified_variants_are_errors() {
    let geo = ("geo.mesh", GEO_COLOR);
    let error = compile_error(&[geo, ("main.mesh", "import \"geo\"\nfn main() -> Int:\n    let c = geo.Color:Nope\n    return 0\n")]);
    assert!(error.contains("no variant 'Nope'"), "{error}");
    let error = compile_error(&[geo, ("main.mesh", "fn main() -> Int:\n    let c = Color:Red\n    return 0\n")]);
    assert!(error.contains("'Color' is not an enum or a module in scope"), "{error}");
    let error = compile_error(&[geo, ("main.mesh", "import \"geo\"\nfn main() -> Int:\n    let c = geo.Color.Red\n    return 0\n")]);
    assert!(error.contains("written with a colon"), "{error}");
    let error = compile_error(&[geo, ("main.mesh", "import \"geo\"\nfn f(c: geo.Color) -> Int:\n    return match c:\n        geo.Color:Nope => 1\n        _ => 2\nfn main() -> Int:\n    return 0\n")]);
    assert!(error.contains("no variant 'Nope'"), "{error}");
}

// ── `Name:Variant` next to fields, records, values and annotations ──────────────────────

#[test]
fn capitalised_fields_and_record_keys_are_not_variants() {
    // struct Color with a field Red; field reads, a record with capitalised keys and
    // values, shorthand keys, and annotations with a space after the colon.
    let value = run_project(&[(
        "main.mesh",
        "const Blue = 4\nstruct Color:\n    Red: Int\n    Green: Int\nfn red(c: Color) -> Int:\n    return c.Red\nfn main() -> Int:\n    let c = Color(1, 2)\n    let r = (Red: Blue, Green: 3)\n    let t = match r:\n        (Red:, Green:) => Red * 10 + Green\n    return red(c) * 1000 + r.Red * 100 + t\n",
    )]);
    assert_eq!(value, Value::Int(1000 + 400 + 43));
}

#[test]
fn record_patterns_with_capitalised_keys() {
    let value = run_project(&[(
        "main.mesh",
        "fn main() -> Int:\n    let r = (Red: 1, Green: 2)\n    let a = match r:\n        (Red: x, Green: y) => x * 10 + y\n    let b = match r:\n        (Red:, Green:) => Red + Green\n    return a * 100 + b\n",
    )]);
    assert_eq!(value, Value::Int(1203));
}

#[test]
fn record_value_may_be_a_qualified_variant() {
    let value = run_project(&[(
        "main.mesh",
        "enum Color:\n    Red\n    Green\nstruct Color2:\n    Red: Int\nfn main() -> Int:\n    let r = (Red: Color:Green)\n    let s = Color2(5)\n    return match r:\n        (Red: Color:Green) => s.Red\n        _ => 0\n",
    )]);
    assert_eq!(value, Value::Int(5));
}

#[test]
fn record_key_without_a_space_is_read_as_a_variant_and_says_so() {
    let error = compile_error(&[(
        "main.mesh",
        "const Blue = 4\nfn main() -> Int:\n    let r = (Red:Blue)\n    return 0\n",
    )]);
    assert!(error.contains("'Red' is not an enum") && error.contains("space after the colon"), "{error}");
}

#[test]
fn struct_and_enum_with_one_name_in_a_module_is_an_error() {
    let error = compile_error(&[(
        "main.mesh",
        "struct Color:\n    Red: Int\nenum Color:\n    Red\nfn main() -> Int:\n    return 0\n",
    )]);
    assert!(error.contains("Duplicate declaration of 'Color'"), "{error}");
}

#[test]
fn value_named_like_an_enum_shadows_it_for_dot_not_for_colon() {
    let value = run_project(&[(
        "main.mesh",
        "enum Color:\n    Red\n    Green\nfn pick(Color) -> Int:\n    return Color.Red\nfn main() -> Int:\n    let Color = (Red: 8, Green: 1)\n    let v = Color:Green\n    let n = match v:\n        :Green => Color.Red\n        _ => 0\n    return n * 10 + pick((Red: 2))\n",
    )]);
    assert_eq!(value, Value::Int(82));
}

#[test]
fn dot_on_an_enum_without_a_shadowing_value_is_an_error() {
    let error = compile_error(&[(
        "main.mesh",
        "enum Color:\n    Red\nfn main() -> Int:\n    let c = Color.Red\n    return 0\n",
    )]);
    assert!(error.contains("written with a colon: Color:Red"), "{error}");
}

#[test]
fn fields_of_a_value_can_be_assigned() {
    let value = run_project(&[(
        "main.mesh",
        "enum Color:\n    Red\nfn main() -> Int:\n    let Color = (Red: 1, Green: 2)\n    Color.Red = 5\n    Color.Green += 10\n    return Color.Red * 100 + Color.Green\n",
    )]);
    assert_eq!(value, Value::Int(512));
}

#[test]
fn local_value_shadows_a_namespace_for_dot_but_not_for_variants() {
    let value = run_project(&[
        ("geo.mesh", "enum Shade:\n    Red\n    Blue\n"),
        (
            "main.mesh",
            "import \"geo\"\nfn main() -> Int:\n    let geo = (Color: (Red: 3))\n    let s = geo.Shade:Blue\n    return match s:\n        :Blue => geo.Color.Red\n        _ => 0\n",
        ),
    ]);
    assert_eq!(value, Value::Int(3));
}

#[test]
fn enum_in_a_namespace_is_reached_with_a_colon_and_its_dot_form_is_an_error() {
    let error = compile_error(&[
        ("geo.mesh", "enum Color:\n    Red\n"),
        ("main.mesh", "import \"geo\"\nfn main() -> Int:\n    let c = geo.Color.Red\n    return 0\n"),
    ]);
    assert!(error.contains("written with a colon"), "{error}");
}

#[test]
fn augmented_assignment_reaches_fields_and_elements() {
    let value = run_project(&[(
        "main.mesh",
        "fn main() -> Int:\n    let p = (x: 1, y: 2)\n    p.y += 10\n    p.x *= 7\n    let a = [1, 2, 3]\n    a[1] += 5\n    return p.x * 1000 + p.y * 10 + a[1]\n",
    )]);
    assert_eq!(value, Value::Int(7000 + 120 + 7));
}

#[test]
fn top_level_const_must_be_a_literal_when_main_exists() {
    let error = compile_error(&[(
        "main.mesh",
        "const Color = (Red: 7)\nfn main() -> Int:\n    return Color.Red\n",
    )]);
    assert!(error.contains("top-level const 'Color' must be a literal"), "{error}");
}

// ── `static`: module-level records and arrays ──────────────────────────────────────────

const GEO_STATICS: &str = "static Origin = (x: 3, y: 4)\nstatic Pts = [1, 2, 3]\nstatic Both = (o: Origin, n: -5, t: (1, 2))\nfn norm2() -> Int:\n    return Origin.x * Origin.x + Origin.y * Origin.y\n";

#[test]
fn static_objects_are_read_through_the_namespace_and_by_name() {
    let value = run_project(&[
        ("geo.mesh", GEO_STATICS),
        (
            "main.mesh",
            "import \"geo\"\nstatic Local = (a: 10)\nfn main() -> Int:\n    geo.Origin.x = 100\n    return geo.Origin.x + geo.norm2() + geo.Both.o.x * 100000 + Local.a\n",
        ),
    ]);
    // The change is to this process's one instance, which `geo.norm2` reads too; `Both` was built
    // from the template, so it still holds 3.
    assert_eq!(value, Value::Int(310126));
}

#[test]
fn static_objects_can_be_destructured_out_of_an_import() {
    let value = run_project(&[
        ("geo.mesh", GEO_STATICS),
        (
            "main.mesh",
            "import (Origin:, Pts: P) from \"geo\"\nfn main() -> Int:\n    return Origin.y + P[0]\n",
        ),
    ]);
    assert_eq!(value, Value::Int(5));
}

#[test]
fn static_in_a_module_without_main_is_one_instance_a_variable_can_alias() {
    let value = run_project(&[(
        "main.mesh",
        "static A = [10, 20]\nfn main() -> Int:\n    let s = A\n    s[0] = 99\n    return A[0] * 1000 + s[0]\n",
    )]);
    assert_eq!(value, Value::Int(99099));
}

#[test]
fn a_static_can_be_assigned_to_and_the_change_stays_in_this_process() {
    let value = run_project(&[(
        "main.mesh",
        "static Cfg = (port: 8080, names: [1, 2, 3])\nfn bump():\n    Cfg.port += 1\n    Cfg.names[0] = 7\nfn worker():\n    Cfg.port = 9\n    send(0, Cfg.port)\nfn main() -> Int:\n    bump()\n    bump()\n    spawn worker()\n    let got = receive()\n    return got * 1000000 + Cfg.port * 10 + Cfg.names[0]\n",
    )]);
    // `bump` twice in main: 8082 and 7. The worker had its own copy: it set 9 and main never saw it.
    assert_eq!(value, Value::Int(9_000_000 + 80_820 + 7));
}

#[test]
fn a_static_const_is_frozen_shared_and_cannot_be_assigned_to() {
    let value = run_project(&[(
        "main.mesh",
        "static const Cfg = (port: 8080, names: [1, 2, 3])\nfn worker():\n    send(0, Cfg.port + Cfg.names[2])\nfn main() -> Int:\n    spawn worker()\n    return receive() + Cfg.names[0]\n",
    )]);
    assert_eq!(value, Value::Int(8084));
    // Frozen-ness is tracked by the interpreter; native code holds a copy that can change.
    let frozen = run_error("static const Cfg = (port: 1)\nfn main() -> Int:\n    if is_frozen(Cfg):\n        return 1\n    return 0\n");
    assert_eq!(format!("{:?}", frozen.unwrap()), "Int(1)");
    for body in ["O.x = 1", "O.x += 1", "O.a[0] = 1", "O.a[0] += 1"] {
        let error = compile_error(&[(
            "main.mesh",
            &format!("static const O = (x: 1, a: [1])\nfn main() -> Int:\n    {body}\n    return 0\n"),
        )]);
        assert!(error.contains("A static const cannot be assigned to"), "{body}: {error}");
    }
    let error = compile_error(&[
        ("geo.mesh", "static const Origin = (x: 1)\n"),
        ("main.mesh", "import \"geo\"\nfn main() -> Int:\n    geo.Origin.x = 2\n    return 0\n"),
    ]);
    assert!(error.contains("A static const cannot be assigned to"), "{error}");
    let changed = run_error("static const A = [10, 20]\nfn main() -> Int:\n    let s = A\n    s[0] = 99\n    return s[0]\n");
    assert!(changed.unwrap_err().contains("frozen"));
    let thawed = run_error("static const A = [10, 20]\nfn main() -> Int:\n    let s = thaw(A)\n    s[0] = 99\n    return A[0] * 1000 + s[0]\n");
    assert_eq!(format!("{:?}", thawed.unwrap()), "Int(10099)");
}

#[test]
fn a_static_holds_only_literals_and_earlier_statics() {
    for src in [
        "fn f() -> Int:\n    return 1\nstatic A = (x: f())\nfn main() -> Int:\n    return 0\n",
        "static A = (x: B)\nstatic B = (y: 1)\nfn main() -> Int:\n    return 0\n",
        "static A = 1 + 2\nfn main() -> Int:\n    return 0\n",
    ] {
        let error = compile_error(&[("main.mesh", src)]);
        assert!(error.contains("may only hold literals"), "{src}: {error}");
    }
}

#[test]
fn a_static_and_another_name_clash() {
    let error = compile_error(&[(
        "main.mesh",
        "static O = (x: 2)\nstatic O = (x: 3)\nfn main() -> Int:\n    return 0\n",
    )]);
    assert!(error.contains("Duplicate declaration of 'O'"), "{error}");
}

/// Run a one-file program and give the process's error instead of panicking. The interpreter
/// tracks frozen-ness, so this does not also run native code.
fn run_error(source: &str) -> Result<Value, String> {
    use vmm::vm::IonVM;
    let (dir, result) = project(&[("main.mesh", source)]);
    let bytecode = result.unwrap_or_else(|e| panic!("does not compile: {}", e));
    let mut vm = IonVM::new(bytecode).map_err(|_| "vm init".to_string())?;
    let outcome = vm.run().map(|_| vm.entrypoint_return().unwrap());
    let _ = std::fs::remove_dir_all(&dir);
    outcome
}

// ── `shared static`: one value for every process, changed by compare-and-swap ──────────

#[test]
fn a_shared_static_is_one_value_every_process_sees() {
    let value = run_project(&[(
        "main.mesh",
        "shared static Cfg = (port: 8080, names: [1, 2, 3])\nfn worker():\n    Cfg.port += 1\n    Cfg.names[0] = 7\n    send(0, 1)\nfn main() -> Int:\n    spawn worker()\n    let done = receive()\n    return Cfg.port * 100 + Cfg.names[0] + done\n",
    )]);
    // The worker's change is seen here (plain `static` would have kept it in the worker).
    assert_eq!(value, Value::Int(808_108));
}

#[test]
fn no_default_update_to_a_shared_static_is_lost_under_contention() {
    let worker = "fn worker(me: Int):\n    let i = 0\n    while i < 40:\n        Counter.n += 1\n        Counter.by[me] += 1\n        i = i + 1\n    send(0, 1)\n";
    let main = "fn main() -> Int:\n    spawn worker(0)\n    spawn worker(1)\n    spawn worker(2)\n    spawn worker(3)\n    let k = 0\n    while k < 4:\n        receive()\n        k = k + 1\n    return Counter.n * 1000 + Counter.by[0] + Counter.by[1] + Counter.by[2] + Counter.by[3]\n";
    let source = format!("shared static Counter = (n: 0, by: [0, 0, 0, 0])\n{worker}{main}");
    let value = run_project(&[("main.mesh", &source)]);
    assert_eq!(value, Value::Int(160_000 + 160));
}

#[test]
fn an_explicit_exclusive_update_is_the_default_one() {
    let source = "shared static Counter = (n: 0)\nfn worker():\n    let i = 0\n    while i < 40:\n        exclusive Counter.n += 1\n        i = i + 1\n    send(0, 1)\nfn main() -> Int:\n    spawn worker()\n    spawn worker()\n    spawn worker()\n    let k = 0\n    while k < 3:\n        receive()\n        k = k + 1\n    return Counter.n\n";
    let value = run_project(&[("main.mesh", source)]);
    assert_eq!(value, Value::Int(120));
}

#[test]
fn a_signal_wakes_one_waiter_per_firing_and_a_firing_with_no_waiter_is_lost() {
    let source = "fn worker(s):\n    let claim = signal_wait(s)\n    let v = claim_value(claim)\n    claim_done(claim)\n    send(0, v)\nfn main() -> Int:\n    let (t, s) = signal()\n    let lost = signal_fire(t, 9)\n    spawn worker(s)\n    spawn worker(s)\n    let got = 0\n    let woken = 0\n    while woken < 2:\n        if signal_fire(t, 5):\n            got = got + receive()\n            woken = woken + 1\n    return got * 10 + woken\n";
    // `lost` fired before anybody waited, so it woke nobody and no 9 arrives.
    let value = run_project(&[("main.mesh", source)]);
    assert_eq!(value, Value::Int(102));
}

#[test]
fn a_claim_dropped_without_done_passes_the_firing_to_the_next_waiter() {
    let source = "fn worker(s):\n    let claim = signal_wait(s)\n    send(0, 1)\nfn main() -> Int:\n    let (t, s) = signal()\n    spawn worker(s)\n    spawn worker(s)\n    let fired = false\n    while fired == false:\n        fired = signal_fire(t, 1)\n    let a = receive()\n    let b = receive()\n    return a + b\n";
    // One firing only: the first worker ends without `claim_done`, so the VM fires it again.
    let value = run_project(&[("main.mesh", source)]);
    assert_eq!(value, Value::Int(2));
}

/// Every function of the program runs as native code: none is listed as interpreted.
fn assert_all_native(source: &str) {
    use vmm::vm::IonVM;
    let (dir, result) = project(&[("main.mesh", source)]);
    let bytecode = result.unwrap_or_else(|e| panic!("does not compile: {}", e));
    let vm = IonVM::new_native(bytecode).unwrap_or_else(|_| panic!("vm init"));
    let program = vm.scheduler.native.as_ref().expect("native program");
    let skipped: Vec<_> = program.skipped().into_iter().filter(|(_, reason)| reason != "is built in").collect();
    let count = program.native_count();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(count >= 2, "only {count} native functions");
    assert!(skipped.is_empty(), "interpreted, not native: {skipped:?}");
}

#[test]
fn shared_statics_exclusive_updates_and_signals_run_as_native_code() {
    assert_all_native("shared static Counter = (n: 0, by: [0, 0])\nfn worker(me: Int):\n    Counter.n += 1\n    optimistic Counter.by[me] += 1\n    exclusive Counter.n += 1\n    send(0, 1)\nfn main() -> Int:\n    spawn worker(0)\n    return receive() + Counter.n\n");
    assert_all_native("fn worker(s):\n    let claim = signal_wait(s)\n    let v = claim_value(claim)\n    claim_done(claim)\n    send(0, v)\nfn main() -> Int:\n    let (t, s) = signal()\n    spawn worker(s)\n    return receive()\n");
}

#[test]
fn default_and_optimistic_writers_mixed_lose_no_update_and_nobody_spins() {
    let source = "shared static C = (n: 0)\nfn plain():\n    let i = 0\n    while i < 30:\n        optimistic C.n += 1\n        i = i + 1\n    send(0, 1)\nfn locked():\n    let i = 0\n    while i < 30:\n        C.n += 1\n        i = i + 1\n    send(0, 1)\nfn main() -> Int:\n    spawn plain()\n    spawn plain()\n    spawn locked()\n    spawn locked()\n    let k = 0\n    while k < 4:\n        receive()\n        k = k + 1\n    return C.n\n";
    assert_eq!(run_project(&[("main.mesh", source)]), Value::Int(120));
    assert_all_native(source);
}

#[test]
fn shared_statics_and_signals_survive_a_collection_at_every_allocation() {
    // The checking engine collects at every allocation and checks every address, so a cell, a
    // guard or a claim that the collector lost or moved wrongly shows up.
    use vmm::vm::IonVM;
    let source = "shared static C = (n: 0, xs: [1, 2, 3])\nfn worker(s):\n    let claim = signal_wait(s)\n    claim_done(claim)\n    C.xs[0] += 1\n    exclusive C.n += 1\n    send(0, claim_value(claim))\nfn main() -> Int:\n    let (t, s) = signal()\n    spawn worker(s)\n    let fired = false\n    while fired == false:\n        fired = signal_fire(t, 5)\n    return receive() * 100 + C.n * 10 + C.xs[0]\n";
    let (dir, result) = project(&[("main.mesh", source)]);
    let bytecode = result.unwrap_or_else(|e| panic!("does not compile: {}", e));
    let mut vm = IonVM::new_native_checked(bytecode).unwrap_or_else(|_| panic!("vm init"));
    vm.run().expect("vm run");
    assert_eq!(vm.entrypoint_return().unwrap(), Value::Int(512));
    let _ = std::fs::remove_dir_all(&dir);
}

// ── a deadlock is reported, not a hang ────────────────────────────────────────────────

/// Run a one-file program on the interpreter and on native code, and give each one's error.
fn run_both_errors(source: &str) -> (String, String) {
    use vmm::vm::IonVM;
    let (dir, result) = project(&[("main.mesh", source)]);
    let bytecode = result.unwrap_or_else(|e| panic!("does not compile: {}", e));
    let run = |engine: fn(vmm::bytecode::instruction::Bytecode) -> Result<IonVM, _>| {
        let mut vm = match engine(bytecode.clone()) {
            Ok(vm) => vm,
            Err(_) => panic!("vm init"),
        };
        vm.run().expect_err("the program should report a deadlock")
    };
    let errors = (run(IonVM::new), run(IonVM::new_native));
    let _ = std::fs::remove_dir_all(&dir);
    errors
}

#[test]
fn a_process_waiting_on_a_signal_nobody_fires_is_reported() {
    let source = "fn main() -> Int:\n    let (t, s) = signal()\n    let claim = signal_wait(s)\n    return 1\n";
    let (interpreter, native) = run_both_errors(source);
    for error in [interpreter, native] {
        assert!(error.contains("deadlock") && error.contains("process 0 waits for a firing of signal"), "{error}");
    }
}

#[test]
fn every_waiting_process_is_named_with_what_it_waits_for() {
    let source = "fn worker(s):\n    let claim = signal_wait(s)\n    send(0, 1)\nfn main() -> Int:\n    let (t, s) = signal()\n    spawn worker(s)\n    return receive()\n";
    let (interpreter, native) = run_both_errors(source);
    for error in [interpreter, native] {
        assert!(error.contains("process 0 waits for a message"), "{error}");
        assert!(error.contains("process 1 waits for a firing of signal"), "{error}");
    }
}

#[test]
fn a_program_that_is_not_stuck_is_not_reported() {
    // The worker is woken by the firing in time; a message wait alone is never reported either.
    let source = "fn worker(s):\n    let claim = signal_wait(s)\n    claim_done(claim)\n    send(0, 7)\nfn main() -> Int:\n    let (t, s) = signal()\n    spawn worker(s)\n    let fired = false\n    while fired == false:\n        fired = signal_fire(t)\n    return receive()\n";
    assert_eq!(run_project(&[("main.mesh", source)]), Value::Int(7));
}

#[test]
fn an_optimistic_update_is_a_compare_and_swap_and_loses_nothing_either() {
    let source = "shared static Counter = (n: 0, by: [0, 0, 0, 0])\nfn worker(me: Int):\n    let i = 0\n    while i < 40:\n        optimistic Counter.n += 1\n        optimistic Counter.by[me] += 1\n        i = i + 1\n    send(0, 1)\nfn main() -> Int:\n    spawn worker(0)\n    spawn worker(1)\n    spawn worker(2)\n    spawn worker(3)\n    let k = 0\n    while k < 4:\n        receive()\n        k = k + 1\n    return Counter.n * 1000 + Counter.by[0] + Counter.by[1] + Counter.by[2] + Counter.by[3]\n";
    assert_eq!(run_project(&[("main.mesh", source)]), Value::Int(160_000 + 160));
    assert_all_native(source);
}

#[test]
fn the_default_update_holds_the_cell_only_for_the_edit_so_two_statics_cannot_deadlock() {
    // Each worker changes A from a value that reads B and B from a value that reads A, in opposite
    // orders. The right-hand sides are worked out before the hold, and the hold takes no other
    // lock, so nobody waits for a lock while holding one.
    let source = "shared static A = (n: 0)\nshared static B = (n: 0)\nfn one():\n    let i = 0\n    while i < 30:\n        A.n = B.n + 1\n        B.n = A.n + 1\n        i = i + 1\n    send(0, 1)\nfn two():\n    let i = 0\n    while i < 30:\n        B.n += A.n\n        A.n += B.n\n        i = i + 1\n    send(0, 1)\nfn main() -> Int:\n    spawn one()\n    spawn two()\n    receive()\n    receive()\n    return 1\n";
    assert_eq!(run_project(&[("main.mesh", source)]), Value::Int(1));
}

// ── trigger and sig, `wait until`, `:Closed`, and `wait` arms in `receive:` ─────────────

#[test]
fn only_the_trigger_fires_and_only_the_sig_waits() {
    let (interpreter, native) = run_both_errors_any("fn main() -> Int:\n    let (t, s) = signal()\n    signal_fire(s)\n    return 1\n");
    for error in [interpreter, native] {
        assert!(error.contains("signal_fire") && error.contains("trigger"), "{error}");
    }
    let (interpreter, native) = run_both_errors_any("fn main() -> Int:\n    let (t, s) = signal()\n    let c = signal_wait(t)\n    return 1\n");
    for error in [interpreter, native] {
        assert!(error.contains("signal_wait"), "{error}");
    }
}

/// Like `run_both_errors`, for a program that ends with a process error instead of a deadlock.
fn run_both_errors_any(source: &str) -> (String, String) {
    run_both_errors(source)
}

#[test]
fn wait_until_checks_after_it_enlists_and_a_wake_with_a_false_condition_passes_on() {
    // Two waiters, one permit at a time: each firing is taken by a waiter whose condition holds.
    let source = "shared static Permits = (free: 0)\nfn worker(sig):\n    wait sig until Permits.free > 0:\n        Permits.free -= 1\n    send(0, 7)\nfn main() -> Int:\n    let (trigger, sig) = signal()\n    spawn worker(sig)\n    spawn worker(sig)\n    Permits.free += 1\n    signal_fire(trigger)\n    let a = receive()\n    Permits.free += 1\n    signal_fire(trigger)\n    let b = receive()\n    return a + b + Permits.free\n";
    assert_eq!(run_project(&[("main.mesh", source)]), Value::Int(14));
    assert_all_native(source);
}

#[test]
fn a_stateful_wait_never_misses_a_firing_however_the_processes_interleave() {
    // Each of 6 workers takes one permit; the permits are given one by one. Whatever the order in
    // which workers enlist and firings land, all six finish: no wake-up is lost and none spins.
    let source = "shared static Permits = (free: 0, taken: 0)\nfn worker(sig):\n    wait sig until Permits.free > 0:\n        Permits.free -= 1\n        Permits.taken += 1\n    send(0, 1)\nfn main() -> Int:\n    let (trigger, sig) = signal()\n    let i = 0\n    while i < 6:\n        spawn worker(sig)\n        i = i + 1\n    let k = 0\n    while k < 6:\n        Permits.free += 1\n        signal_fire(trigger)\n        k = k + 1\n    let done = 0\n    while done < 6:\n        receive()\n        done = done + 1\n    return Permits.taken * 10 + Permits.free\n";
    assert_eq!(run_project(&[("main.mesh", source)]), Value::Int(60));
}

#[test]
fn the_last_trigger_dropped_wakes_waiters_with_closed() {
    // The owner makes the signal, hands out the wait side and ends: its trigger goes with it.
    let source = "fn owner(me):\n    let (t, s) = signal()\n    send(me, s)\n    let stop = receive()\n    return 0\nfn waiter(s):\n    let c = signal_wait(s)\n    send(0, claim_closed(c))\nfn main() -> Int:\n    let o = spawn owner(0)\n    let s = receive()\n    spawn waiter(s)\n    spawn waiter(s)\n    send(o, 1)\n    let a = receive()\n    let b = receive()\n    let c = signal_wait(s)\n    if a and b and claim_closed(c):\n        return 2\n    return 0\n";
    assert_eq!(run_project(&[("main.mesh", source)]), Value::Int(2));
}

#[test]
fn a_wait_until_on_a_closed_signal_with_a_false_condition_ends_the_process() {
    let source = "shared static S = (n: 0)\nfn owner(me):\n    let (t, s) = signal()\n    send(me, s)\n    let stop = receive()\n    return 0\nfn main() -> Int:\n    let o = spawn owner(0)\n    let s = receive()\n    send(o, 1)\n    wait s until S.n > 0:\n        S.n += 1\n    return 0\n";
    let (interpreter, native) = run_both_errors_any(source);
    for error in [interpreter, native] {
        assert!(error.contains("closed"), "{error}");
    }
}

#[test]
fn a_receive_can_end_on_a_signal_like_on_a_timeout() {
    // `DatabaseIsDead`: a `wait` arm releases the receive with no message at all.
    let source = "fn session(dead, jobs):\n    receive:\n        (op: \"rows\", data: d) => send(0, d)\n        wait dead as why => send(0, 100)\n        wait jobs as j => send(0, j)\n        after 2000 => send(0, -1)\nfn main() -> Int:\n    let (dead_trigger, dead) = signal()\n    let (jobs_trigger, jobs) = signal()\n    let p = spawn session(dead, jobs)\n    let a = receive:\n        (x: 1) => 0\n        after 100 => 1\n    signal_fire(jobs_trigger, 5)\n    let b = receive()\n    let q = spawn session(dead, jobs)\n    send(q, (op: \"rows\", data: 3))\n    let c = receive()\n    let r = spawn session(dead, jobs)\n    let t = receive:\n        after 100 => 0\n    signal_fire(dead_trigger, :Dead)\n    let d = receive()\n    return b * 1000 + c * 100 + d + a\n";
    assert_eq!(run_project(&[("main.mesh", source)]), Value::Int(5401));
    assert_all_native(source);
}

#[test]
fn a_receive_that_ends_on_a_message_gives_a_firing_it_did_not_take_to_the_next_waiter() {
    // The session takes a message and leaves; the signal it had enlisted on is then free for the
    // other waiter, which takes the one firing.
    let source = "fn session(jobs):\n    receive:\n        (op: \"stop\") => send(0, 1)\n        wait jobs as j => send(0, j)\nfn other(jobs):\n    let c = signal_wait(jobs)\n    send(0, claim_value(c))\nfn main() -> Int:\n    let (t, jobs) = signal()\n    let p = spawn session(jobs)\n    let a = receive:\n        after 100 => 0\n    send(p, (op: \"stop\"))\n    let one = receive()\n    spawn other(jobs)\n    let b = receive:\n        after 100 => 0\n    signal_fire(t, 9)\n    let two = receive()\n    return one * 10 + two\n";
    assert_eq!(run_project(&[("main.mesh", source)]), Value::Int(19));
}

#[test]
fn a_receive_with_a_wait_arm_and_a_message_already_queued_takes_the_message_first() {
    let source = "fn session(jobs):\n    receive:\n        wait jobs as j => send(0, j)\n        (op: \"go\") => send(0, 1)\nfn main() -> Int:\n    let (t, jobs) = signal()\n    let p = spawn session(jobs)\n    send(p, (op: \"go\"))\n    let a = receive()\n    return a\n";
    assert_eq!(run_project(&[("main.mesh", source)]), Value::Int(1));
}

#[test]
fn the_signal_examples_run_on_both_engines() {
    let gate = include_str!("../../examples/signals/gate.mesh");
    assert_eq!(run_project(&[("main.mesh", gate)]), Value::Int(4));
    let dead = include_str!("../../examples/signals/database_is_dead.mesh");
    assert_eq!(run_project(&[("main.mesh", dead)]), Value::Int(3));
    let semaphore = include_str!("../../examples/signals/semaphore.mesh");
    let mutex = include_str!("../../examples/signals/mutex.mesh");
    let pool = include_str!("../../examples/signals/pool.mesh");
    // The check and the take are one step, so these hold on every run, not most of them.
    for _ in 0..20 {
        assert_eq!(run_project(&[("main.mesh", semaphore)]), Value::Int(1));
        assert_eq!(run_project(&[("main.mesh", mutex)]), Value::Int(20));
        assert_eq!(run_project(&[("main.mesh", pool)]), Value::Int(1));
    }
}

#[test]
fn a_wait_until_takes_its_share_in_one_step_so_two_users_never_get_the_last_permit() {
    // One permit, eight users that each take it, hold it while they count and give it back. If the
    // check and the take were two steps, two users could be inside at once.
    let source = "shared static P = (free: 1, inside: 0, clash: 0)\nfn user(sig, t):\n    wait sig until P.free > 0:\n        P.free -= 1\n        P.inside += 1\n        if P.inside > 1:\n            P.clash += 1\n    let i = 0\n    while i < 200:\n        i = i + 1\n    P.inside -= 1\n    P.free += 1\n    signal_fire(t)\n    send(0, 1)\nfn main() -> Int:\n    let (t, sig) = signal()\n    let i = 0\n    while i < 8:\n        spawn user(sig, t)\n        i = i + 1\n    let done = 0\n    while done < 8:\n        receive()\n        done = done + 1\n    return P.clash * 10 + P.free\n";
    for _ in 0..20 {
        assert_eq!(run_project(&[("main.mesh", source)]), Value::Int(1));
    }
}

#[test]
fn a_wait_until_holds_every_shared_static_its_condition_reads() {
    // The condition reads two statics; the block changes both while both are held.
    let source = "shared static A = (n: 1)\nshared static B = (n: 1)\nfn user(sig, t):\n    wait sig until A.n > 0 and B.n > 0:\n        A.n -= 1\n        B.n -= 1\n    let i = 0\n    while i < 100:\n        i = i + 1\n    A.n += 1\n    B.n += 1\n    signal_fire(t)\n    send(0, 1)\nfn main() -> Int:\n    let (t, sig) = signal()\n    let i = 0\n    while i < 6:\n        spawn user(sig, t)\n        i = i + 1\n    let done = 0\n    while done < 6:\n        receive()\n        done = done + 1\n    return A.n * 10 + B.n\n";
    for _ in 0..10 {
        assert_eq!(run_project(&[("main.mesh", source)]), Value::Int(11));
    }
}

#[test]
fn the_block_of_a_wait_until_that_holds_a_static_may_not_wait_receive_spawn_leave_or_touch_another() {
    let head = "shared static A = (n: 1)\nshared static B = (n: 1)\nfn w() -> Int:\n    return 0\nfn main() -> Int:\n    let (t, sig) = signal()\n    wait sig until A.n > 0:\n";
    for (body, what) in [
        ("        let m = receive()\n", "receive"),
        ("        spawn w()\n", "spawn"),
        ("        B.n += 1\n", "another shared static"),
        ("        return 1\n", "return"),
    ] {
        let source = format!("{head}{body}    return 0\n");
        let error = compile_error(&[("main.mesh", &source)]);
        assert!(error.contains("wait until") && error.contains("held"), "{what}: {error}");
    }
    // Without a shared static in the condition there is no hold, and no rule.
    let free = "fn main() -> Int:\n    let (t, sig) = signal()\n    signal_fire(t)\n    let n = 1\n    wait sig until n > 0:\n        let m = 2\n    return 0\n";
    assert_eq!(run_project(&[("main.mesh", free)]), Value::Int(0));
}
