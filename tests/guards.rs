use std::path::{Path, PathBuf};

const MODULE_LINES: usize = 400;

const RUNTIME_DEPENDENCIES: usize = 24;

const TOML_FILES: [&str; 5] = [
    "Cargo.toml",
    "clippy.toml",
    "deny.toml",
    "rust-toolchain.toml",
    ".rumdl.toml",
];

fn module_size(text: &str) -> Result<(), &'static str> {
    if text.lines().filter(|line| !line.trim().is_empty()).count() > MODULE_LINES {
        return Err("GEN-EP-006: module exceeds 400 non-blank lines");
    }
    Ok(())
}

fn toml_comments(text: &str) -> Result<(), &'static str> {
    if text.lines().any(|line| line.trim_start().starts_with('#')) {
        return Err("GEN-CS-001: TOML files contain no comment lines");
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Quote {
    Single,
    Double,
}

fn powershell_comments(text: &str) -> Result<(), &'static str> {
    let mut quote = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(Quote::Single) => {
                if ch == '\'' && chars.next_if_eq(&'\'').is_none() {
                    quote = None;
                }
            }
            Some(Quote::Double) => {
                if ch == '`' {
                    let _ = chars.next();
                } else if ch == '"' {
                    quote = None;
                }
            }
            None => match ch {
                '\'' => quote = Some(Quote::Single),
                '"' => quote = Some(Quote::Double),
                '#' => return Err("GEN-CS-001: PowerShell files contain no comments"),
                '<' if chars.peek() == Some(&'#') => {
                    return Err("GEN-CS-001: PowerShell files contain no comments");
                }
                _ => {}
            },
        }
    }
    Ok(())
}

fn dependency_count(manifest: &toml::Value) -> Result<(), &'static str> {
    let base = manifest
        .get("dependencies")
        .and_then(toml::Value::as_table)
        .ok_or("dependencies must be declared")?
        .len();
    let target = manifest
        .get("target")
        .and_then(toml::Value::as_table)
        .map(|targets| {
            targets
                .values()
                .map(|target| {
                    target
                        .get("dependencies")
                        .and_then(toml::Value::as_table)
                        .map_or(0, toml::Table::len)
                })
                .sum::<usize>()
        })
        .unwrap_or_default();
    if base + target > RUNTIME_DEPENDENCIES {
        return Err("GEN-EP-008: runtime dependency ceiling exceeded");
    }
    Ok(())
}

fn gate(text: &str) -> Result<(), String> {
    for required in [
        "ast-grep scan",
        "cargo fmt --check",
        "cargo clippy",
        "cargo check",
        "cargo build",
        "cargo test",
        "cargo doc",
        "cargo deny",
    ] {
        if !text
            .lines()
            .any(|line| !line.trim_start().starts_with('#') && line.contains(required))
        {
            return Err(format!("GEN-EP-010: gate is missing {required}"));
        }
    }
    if text.contains("|| true") {
        return Err("gate cannot silently ignore failures".into());
    }
    Ok(())
}

fn sources(directory: &Path) -> Vec<PathBuf> {
    let mut result = Vec::new();
    for entry in std::fs::read_dir(directory).expect("source directory is readable") {
        let path = entry.expect("directory entry is readable").path();
        if path.is_dir() {
            result.extend(sources(&path));
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            result.push(path);
        }
    }
    result
}

#[test]
fn repository_invariants_are_present_and_valid() {
    assert_eq!(MODULE_LINES, 400);
    assert_eq!(RUNTIME_DEPENDENCIES, 24);
    for directory in ["src", "tests", "examples"] {
        let files = sources(Path::new(directory));
        assert!(
            !files.is_empty(),
            "the source guard must not silently inspect nothing"
        );
        for path in files {
            let text = std::fs::read_to_string(&path).expect("Rust source is readable");
            assert!(
                module_size(&text).is_ok(),
                "{} exceeds the 400 non-blank-line module ceiling",
                path.display()
            );
        }
    }
    for path in TOML_FILES {
        let text = std::fs::read_to_string(path).expect("TOML file is readable");
        assert!(
            toml_comments(&text).is_ok(),
            "{path} contains a comment line"
        );
    }
    assert!(
        powershell_comments(
            &std::fs::read_to_string("install.ps1").expect("installer is readable")
        )
        .is_ok(),
        "install.ps1 contains a comment"
    );
    let manifest: toml::Value = toml::from_str(include_str!("../Cargo.toml")).unwrap();
    assert!(dependency_count(&manifest).is_ok());
    assert!(gate(include_str!("../scripts/check")).is_ok());
    assert!(Path::new("Cargo.lock").is_file());
    assert!(Path::new("rust-toolchain.toml").is_file());
    assert!(Path::new(".github/workflows/check.yaml").is_file());
}

#[test]
fn module_guard_enforces_both_sides_of_the_boundary() {
    assert!(module_size(&"line\n".repeat(MODULE_LINES)).is_ok());
    assert!(module_size(&"line\n\n  \n\t\n".repeat(MODULE_LINES)).is_ok());
    assert!(module_size(&"line\n".repeat(MODULE_LINES + 1)).is_err());
}

#[test]
fn toml_comment_guard_rejects_comment_lines_only() {
    assert!(toml_comments("key = \"#value\"\n[table]\nname = 1 \n").is_ok());
    assert!(toml_comments("# heading\nkey = 1\n").is_err());
    assert!(toml_comments("key = 1\n    # indented\n").is_err());
}

#[test]
fn powershell_comment_guard_rejects_line_and_block_comments() {
    assert!(powershell_comments("$x = 'a#b'\n$y = 'it''s # ok'\nWrite-Host \"`\"#<#\"\n").is_ok());
    assert!(powershell_comments("# note\n$x = 1\n").is_err());
    assert!(powershell_comments("$x = 1\n    #requires -Version 5\n").is_err());
    assert!(powershell_comments("$x = 1 # trailing\n").is_err());
    assert!(powershell_comments("$x = 'a#b' # trailing\n").is_err());
    assert!(powershell_comments("$x = \"a``\" # trailing\n").is_err());
    assert!(powershell_comments("<# block #>\n").is_err());
    assert!(powershell_comments("$x = 1 <# inline block #>\n").is_err());
}

#[test]
fn dependency_guard_rejects_over_budget_and_missing_manifests() {
    let table = (0..RUNTIME_DEPENDENCIES)
        .map(|index| (format!("crate-{index}"), toml::Value::String("1".into())))
        .collect::<toml::Table>();
    let mut manifest = toml::Value::Table(toml::Table::from_iter([(
        "dependencies".into(),
        toml::Value::Table(table),
    )]));
    assert!(dependency_count(&manifest).is_ok());
    manifest["dependencies"]
        .as_table_mut()
        .unwrap()
        .insert("extra".into(), toml::Value::String("1".into()));
    assert!(dependency_count(&manifest).is_err());
    assert!(dependency_count(&toml::Value::Table(toml::Table::new())).is_err());
}

#[test]
fn missing_commented_or_ignored_gate_steps_are_rejected() {
    let valid = include_str!("../scripts/check");
    assert!(gate(valid).is_ok());
    assert!(gate("").is_err());
    assert!(gate(&valid.replace("cargo deny", "# cargo deny")).is_err());
    assert!(gate(&valid.replace("ast-grep scan", "# ast-grep scan")).is_err());
    assert!(gate(&format!("{valid}\ntrue || true")).is_err());
}

fn scan(script: &str, text: &str) -> bool {
    let dir = tempfile::tempdir().expect("scratch directory is created");
    let root = dir.path();
    std::fs::create_dir_all(root.join(".ast-grep/rules")).expect("rule directory is created");
    std::fs::create_dir_all(root.join("scripts")).expect("script directory is created");
    for file in [
        ".ast-grep/sgconfig.yml",
        ".ast-grep/rules/no-comments-bash.yml",
    ] {
        std::fs::copy(file, root.join(file)).expect("ast-grep config is copied");
    }
    std::fs::write(root.join("scripts").join(script), text).expect("script is written");
    std::process::Command::new("ast-grep")
        .args([
            "scan",
            "-c",
            ".ast-grep/sgconfig.yml",
            "--no-ignore",
            "hidden",
        ])
        .current_dir(root)
        .output()
        .expect("ast-grep is installed")
        .status
        .success()
}

#[test]
fn comment_ban_scans_extensionless_gate_scripts() {
    for script in ["check", "container-check"] {
        let path = format!("scripts/{script}");
        let text = std::fs::read_to_string(&path).expect("gate script is readable");
        assert!(scan(script, &text), "{path} should pass the comment ban");
        assert!(
            !scan(script, &format!("{text}# note\n")),
            "{path} comments must fail the comment ban"
        );
    }
}
