//! `bage show` and `bage apply` on one block of each light language,
//! through the built binary: the block `show` lists is the block `apply`
//! replaces, byte for byte.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

/// Runs the bage binary with `args`, failing on a non-zero exit.
fn bage(args: &[&str]) -> Vec<u8> {
    let out = Command::new(env!("CARGO_BIN_EXE_bage"))
        .args(args)
        .output()
        .expect("bage runs");
    assert!(
        out.status.success(),
        "bage {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// The outline `bage show --format json` lists for `file`.
fn show(file: &Path) -> Vec<Value> {
    let out = bage(&["show", "--file", file.to_str().unwrap(), "--format", "json"]);
    let v: Value = serde_json::from_slice(&out).unwrap();
    v["outline"].as_array().unwrap().clone()
}

/// Copies `testdata/grammars/<name>` into a fresh folder, finds the first
/// block of `kind` named `block`, replaces `from` with `to` inside it with
/// `bage apply` anchored by the block's span and region_hash, and checks
/// that only those bytes changed and that the block is still listed.
fn show_then_apply(name: &str, kind: &str, block: &str, from: &str, to: &str) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(name);
    let src = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/grammars/");
    let before = std::fs::read_to_string(format!("{src}{name}")).unwrap();
    std::fs::write(&file, &before).unwrap();

    let outline = show(&file);
    let b = outline
        .iter()
        .find(|b| b["kind"] == kind && b["name"] == block)
        .unwrap_or_else(|| panic!("{name}: no {kind} {block:?} in {outline:?}"));
    let start = b["start_byte"].as_u64().unwrap() as usize;
    let end = b["end_byte"].as_u64().unwrap() as usize;
    let old = &before[start..end];
    assert!(old.contains(from), "{name}: {from:?} not in {old:?}");
    let new = old.replacen(from, to, 1);

    bage(&[
        "apply",
        "--file",
        file.to_str().unwrap(),
        "--start",
        &start.to_string(),
        "--end",
        &end.to_string(),
        "--region-hash",
        b["region_hash"].as_str().unwrap(),
        "--text",
        &new,
    ]);

    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        after,
        format!("{}{new}{}", &before[..start], &before[end..])
    );
    assert!(
        show(&file)
            .iter()
            .any(|b| b["kind"] == kind && b["name"] == block),
        "{name}: {kind} {block:?} is gone after the edit"
    );
}

#[test]
fn just_recipe() {
    show_then_apply("justfile", "recipe", "build", "echo done", "echo built");
}

#[test]
fn svelte_script_function() {
    show_then_apply(
        "Counter.svelte",
        "function_declaration",
        "increment",
        "count += 1;",
        "count += 2;",
    );
}

#[test]
fn vue_script_function() {
    show_then_apply(
        "Counter.vue",
        "function_declaration",
        "increment",
        "count.value += 1;",
        "count.value += 2;",
    );
}

#[test]
fn astro_script_function() {
    show_then_apply(
        "page.astro",
        "function_declaration",
        "greet",
        "'Hello!'",
        "'Hi!'",
    );
}

#[test]
fn ruby_method() {
    show_then_apply("greeter.rb", "method", "greet", "Hello", "Hi");
}

#[test]
fn dockerfile_stage() {
    show_then_apply("Dockerfile", "from_instruction", "build", "1.90", "1.91");
}

#[test]
fn sql_create_table() {
    show_then_apply(
        "schema.sql",
        "statement",
        "users",
        "name TEXT NOT NULL",
        "name TEXT NOT NULL,\n  email TEXT",
    );
}

#[test]
fn ini_section() {
    show_then_apply("config.ini", "section", "server", "8080", "9090");
}

#[test]
fn requirements_line() {
    show_then_apply(
        "requirements.txt",
        "requirement",
        "numpy",
        ">=1.26,<3",
        "==2.1.0",
    );
}

#[test]
fn zsh_function() {
    show_then_apply(
        "functions.zsh",
        "function_definition",
        "greet",
        "hello",
        "hi",
    );
}

#[test]
fn powershell_function() {
    show_then_apply(
        "tools.ps1",
        "function_statement",
        "Get-Greeting",
        "Hello",
        "Hi",
    );
}

#[test]
fn go_mod_requirement() {
    show_then_apply(
        "go.mod",
        "require_spec",
        "golang.org/x/sync",
        "v0.12.0",
        "v0.13.0",
    );
}

#[test]
fn proto_message() {
    show_then_apply(
        "api.proto",
        "message",
        "User",
        "string name = 2;",
        "string name = 2;\n  string email = 3;",
    );
}

#[test]
fn rst_directive() {
    show_then_apply(
        "guide.rst",
        "directive",
        "note",
        "A note body.",
        "A new note.",
    );
}
