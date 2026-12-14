use std::path::{Path, PathBuf};

use super::comments::{powershell_comments, shell_script_comments, toml_comments};

const MODULE_LINES: usize = 400;

const RUNTIME_DEPENDENCIES: usize = 23;

const IGNORED_DIRS: [&str; 3] = ["target", ".git", ".rumdl_cache"];

fn module_size(path: &Path, text: &str) -> Result<(), String> {
    let count = text.lines().filter(|line| !line.trim().is_empty()).count();

    if count > MODULE_LINES {
        return Err(format!(
            "GEN-EP-019: {} has {count} non-blank lines after formatting (ceiling: {MODULE_LINES})",
            path.display()
        ));
    }

    Ok(())
}

fn dependency_count(manifest: &toml::Value) -> Result<(), String> {
    let base = manifest
        .get("dependencies")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| "GEN-EP-025: [dependencies] table is missing from Cargo.toml".to_owned())?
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

    let total = base + target;

    if total > RUNTIME_DEPENDENCIES {
        return Err(format!(
            "GEN-EP-025: Cargo.toml declares {total} runtime dependencies across [dependencies] + [target.*.dependencies] (ceiling: {RUNTIME_DEPENDENCIES})"
        ));
    }

    Ok(())
}

fn deny_config(config: &toml::Value) -> Result<(), String> {
    for section in ["advisories", "licenses", "sources", "bans"] {
        if config
            .get(section)
            .and_then(toml::Value::as_table)
            .is_none()
        {
            return Err(format!(
                "GEN-EP-025: deny.toml is missing [{section}] section"
            ));
        }
    }

    let allow = config
        .get("bans")
        .and_then(|bans| bans.get("build"))
        .and_then(|build| build.get("allow-build-scripts"))
        .and_then(toml::Value::as_array);

    if allow.is_none() {
        return Err("GEN-EP-025: deny.toml is missing [bans.build].allow-build-scripts".into());
    }

    Ok(())
}

fn gate(text: &str) -> Result<(), String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();

    for required in [
        "set -euo pipefail",
        "ast-grep scan",
        "cargo fmt --check",
        "cargo clippy",
        "cargo check",
        "cargo build",
        "cargo test",
        "cargo doc",
        "rumdl check",
        "bash -n",
        "cargo deny",
    ] {
        if !lines.iter().any(|line| line.contains(required)) {
            return Err(format!("GEN-EP-010: gate is missing {required}"));
        }
    }

    if lines
        .iter()
        .any(|line| line.contains("cargo clippy") && !line.contains("-D warnings"))
    {
        return Err("GEN-RS-019: cargo clippy in gate must pass -D warnings".into());
    }

    if lines.iter().any(|line| {
        line.contains("cargo ") && !line.contains("cargo fmt") && !line.contains("--locked")
    }) {
        return Err("GEN-EP-023: cargo commands in gate must pass --locked".into());
    }

    let fmt_pos = lines
        .iter()
        .position(|line| line.contains("cargo fmt --check"));
    let test_pos = lines.iter().position(|line| line.contains("cargo test"));
    if fmt_pos >= test_pos {
        return Err("GEN-EP-010: cargo fmt --check must run before cargo test".into());
    }

    if text.contains("|| true") {
        return Err("GEN-EP-010: gate cannot silently ignore failures".into());
    }

    Ok(())
}

fn walk_files(root: &Path, include: &impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut result = Vec::new();

    for entry in std::fs::read_dir(root).expect("repository directory is readable") {
        let path = entry.expect("directory entry is readable").path();
        if path.is_dir() {
            if path
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| IGNORED_DIRS.contains(&name))
            {
                continue;
            }
            result.extend(walk_files(&path, include));
        } else if include(&path) {
            result.push(path);
        }
    }

    result.sort();
    result
}

fn discover(root: &Path, extension: &str) -> Vec<PathBuf> {
    walk_files(root, &|path| {
        path.extension().is_some_and(|ext| ext == extension)
    })
}

fn discover_shell_scripts(root: &Path) -> Vec<PathBuf> {
    let mut scripts = discover(root, "sh");
    let scripts_dir = root.join("scripts");
    if scripts_dir.is_dir() {
        scripts.extend(walk_files(&scripts_dir, &|_| true));
    }

    scripts.sort();
    scripts.dedup();
    scripts
}

#[test]
fn repository_invariants_are_present_and_valid() {
    assert_eq!(
        MODULE_LINES, 400,
        "GEN-EP-019 module ceiling is 400 non-blank lines after formatting"
    );
    assert_eq!(
        RUNTIME_DEPENDENCIES, 23,
        "GEN-EP-020/025 runtime dependency ceiling ratcheted to 23 after removing fs2"
    );

    let root = Path::new(".");

    let rust_files = discover(root, "rs");
    assert!(
        !rust_files.is_empty(),
        "the Rust source guard must not silently inspect nothing"
    );
    for path in rust_files {
        let text = std::fs::read_to_string(&path).expect("Rust source is readable");
        if let Err(error) = module_size(&path, &text) {
            panic!("{error}");
        }
    }

    let toml_files = discover(root, "toml");
    assert!(
        !toml_files.is_empty(),
        "the TOML guard must not silently inspect nothing"
    );
    for path in toml_files {
        let text = std::fs::read_to_string(&path).expect("TOML file is readable");
        if let Err(error) = toml_comments(&path, &text) {
            panic!("{error}");
        }
    }

    let ps1_files = discover(root, "ps1");
    assert!(
        !ps1_files.is_empty(),
        "the PowerShell guard must not silently inspect nothing"
    );
    for path in ps1_files {
        let text = std::fs::read_to_string(&path).expect("PowerShell file is readable");
        if let Err(error) = powershell_comments(&path, &text) {
            panic!("{error}");
        }
    }

    let shell_scripts = discover_shell_scripts(root);
    assert!(
        !shell_scripts.is_empty(),
        "the shell script guard must not silently inspect nothing"
    );
    for path in shell_scripts {
        let relative = path.strip_prefix(root).unwrap_or(&path);
        let text = std::fs::read_to_string(&path).expect("shell script is readable");
        if let Err(error) = shell_script_comments(relative, &text) {
            panic!("{error}");
        }
    }

    let manifest: toml::Value =
        toml::from_str(include_str!("../../Cargo.toml")).expect("Cargo.toml is valid TOML");
    if let Err(error) = dependency_count(&manifest) {
        panic!("{error}");
    }

    assert!(Path::new("deny.toml").is_file());
    let deny: toml::Value =
        toml::from_str(include_str!("../../deny.toml")).expect("deny.toml is valid TOML");
    if let Err(error) = deny_config(&deny) {
        panic!("{error}");
    }

    if let Err(error) = gate(include_str!("../../scripts/check")) {
        panic!("{error}");
    }

    assert!(Path::new("Cargo.lock").is_file());
    assert!(Path::new("rust-toolchain.toml").is_file());
}

#[test]
fn module_guard_enforces_both_sides_of_the_boundary() {
    let sample = Path::new("src/sample.rs");
    assert!(module_size(sample, &"line\n".repeat(MODULE_LINES)).is_ok());
    assert!(module_size(sample, &"line\n\n  \n\t\n".repeat(MODULE_LINES)).is_ok());

    let error = module_size(sample, &"line\n".repeat(MODULE_LINES + 1)).unwrap_err();
    assert!(error.contains("GEN-EP-019"), "{error}");
    assert!(error.contains("src/sample.rs"), "{error}");
    assert!(error.contains(&(MODULE_LINES + 1).to_string()), "{error}");
    assert!(error.contains(&MODULE_LINES.to_string()), "{error}");
    assert!(
        error.contains("non-blank lines after formatting"),
        "{error}"
    );
}

#[test]
fn dependency_guard_rejects_over_budget_and_missing_manifests() {
    let make = |count: usize, prefix: &str| -> toml::Table {
        (0..count)
            .map(|i| (format!("{prefix}-{i}"), toml::Value::String("1".into())))
            .collect()
    };

    let mut manifest = toml::Table::new();
    manifest.insert(
        "dependencies".into(),
        toml::Value::Table(make(RUNTIME_DEPENDENCIES, "base")),
    );
    manifest.insert(
        "dev-dependencies".into(),
        toml::Value::Table(make(5, "dev")),
    );
    assert!(dependency_count(&toml::Value::Table(manifest.clone())).is_ok());

    manifest["dependencies"]
        .as_table_mut()
        .expect("dependencies table exists")
        .insert("extra".into(), toml::Value::String("1".into()));
    let error = dependency_count(&toml::Value::Table(manifest)).unwrap_err();
    assert!(error.contains("GEN-EP-025"), "{error}");
    assert!(
        error.contains(&(RUNTIME_DEPENDENCIES + 1).to_string()),
        "{error}"
    );
    assert!(error.contains(&RUNTIME_DEPENDENCIES.to_string()), "{error}");
    assert!(
        error.contains("[dependencies] + [target.*.dependencies]"),
        "{error}"
    );

    let mut target_table = toml::Table::new();
    target_table.insert("dependencies".into(), toml::Value::Table(make(1, "win")));
    let mut targets = toml::Table::new();
    targets.insert("cfg(windows)".into(), toml::Value::Table(target_table));
    let mut combined = toml::Table::new();
    combined.insert(
        "dependencies".into(),
        toml::Value::Table(make(RUNTIME_DEPENDENCIES - 1, "base")),
    );
    combined.insert("target".into(), toml::Value::Table(targets));
    assert!(dependency_count(&toml::Value::Table(combined.clone())).is_ok());

    combined["target"]["cfg(windows)"]["dependencies"]
        .as_table_mut()
        .expect("target dependencies table exists")
        .insert("win-extra".into(), toml::Value::String("1".into()));
    let error = dependency_count(&toml::Value::Table(combined)).unwrap_err();
    assert!(error.contains("GEN-EP-025"), "{error}");
    assert!(
        error.contains(&(RUNTIME_DEPENDENCIES + 1).to_string()),
        "{error}"
    );

    assert!(dependency_count(&toml::Value::Table(toml::Table::new())).is_err());
}

#[test]
fn deny_config_requires_supply_chain_sections() {
    let valid: toml::Value =
        toml::from_str(include_str!("../../deny.toml")).expect("deny.toml is valid TOML");
    assert!(deny_config(&valid).is_ok());

    for section in ["advisories", "licenses", "sources", "bans"] {
        let mut stripped = valid.as_table().expect("deny root is a table").clone();
        stripped.remove(section);
        assert!(
            deny_config(&toml::Value::Table(stripped)).is_err(),
            "{section}"
        );
    }

    let mut no_allow = valid.as_table().expect("deny root is a table").clone();
    no_allow["bans"]
        .as_table_mut()
        .expect("bans section is a table")
        .remove("build");
    assert!(deny_config(&toml::Value::Table(no_allow)).is_err());
}

#[test]
fn tree_discovery_prunes_build_and_vcs_directories() {
    let dir = tempfile::tempdir().expect("scratch directory is created");
    let root = dir.path();

    for file in [
        "src/lib.rs",
        "nested/cfg.toml",
        "scripts/run.ps1",
        "target/gen.rs",
        ".git/config.toml",
        ".rumdl_cache/cache.toml",
    ] {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().expect("fixture path has parent"))
            .expect("fixture directory is created");
        std::fs::write(&path, "").expect("fixture file is written");
    }

    assert_eq!(discover(root, "rs"), vec![root.join("src/lib.rs")]);
    assert_eq!(discover(root, "toml"), vec![root.join("nested/cfg.toml")]);
    assert_eq!(discover(root, "ps1"), vec![root.join("scripts/run.ps1")]);
}

#[test]
fn shell_script_discovery_includes_scripts_and_sh_files() {
    let dir = tempfile::tempdir().expect("scratch directory is created");
    let root = dir.path();

    for file in [
        "install.sh",
        "nested/deploy.sh",
        "scripts/check",
        "scripts/release",
        "scripts/nested/helper.sh",
        "src/lib.rs",
        "target/gen.sh",
        ".git/hook.sh",
        ".rumdl_cache/cache.sh",
    ] {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().expect("fixture path has parent"))
            .expect("fixture directory is created");
        std::fs::write(&path, "").expect("fixture file is written");
    }

    assert_eq!(
        discover_shell_scripts(root),
        vec![
            root.join("install.sh"),
            root.join("nested/deploy.sh"),
            root.join("scripts/check"),
            root.join("scripts/nested/helper.sh"),
            root.join("scripts/release"),
        ]
    );
}

#[test]
fn missing_commented_or_ignored_gate_steps_are_rejected() {
    let valid = include_str!("../../scripts/check");
    assert!(gate(valid).is_ok());

    assert!(gate("").is_err());
    assert!(gate(&valid.replace("set -euo pipefail", "")).is_err());
    assert!(gate(&valid.replace("cargo deny", "# cargo deny")).is_err());
    assert!(gate(&valid.replace("ast-grep scan", "# ast-grep scan")).is_err());
    assert!(gate(&valid.replace("rumdl check", "# rumdl check")).is_err());
    assert!(gate(&valid.replace("bash -n", "# bash -n")).is_err());
    assert!(gate(&valid.replace("-D warnings", "")).is_err());
    assert!(gate(&valid.replace("cargo test --locked", "cargo test")).is_err());
    assert!(
        gate(&format!(
            "{}\ncargo fmt --check",
            valid.replace("cargo fmt --check", "")
        ))
        .is_err()
    );
    assert!(gate(&format!("{valid}\ntrue || true")).is_err());
}
