use std::path::Path;

#[derive(Clone, Copy)]
enum TomlQuote {
    Single,
    Double,
    MultiSingle,
    MultiDouble,
}

pub(crate) fn toml_comments(path: &Path, text: &str) -> Result<(), String> {
    let chars: Vec<char> = text.chars().collect();
    let mut state = None;
    let mut line = 1_usize;
    let mut i = 0_usize;

    while i < chars.len() {
        match (state, chars[i]) {
            (None, '\n') => {
                line += 1;
                i += 1;
            }
            (None, '#') => {
                return Err(format!(
                    "GEN-CS-001: {}:{line} contains a TOML comment",
                    path.display()
                ));
            }
            (None, '"') if chars.get(i..i + 3) == Some(&['"', '"', '"']) => {
                state = Some(TomlQuote::MultiDouble);
                i += 3;
            }
            (None, '"') => {
                state = Some(TomlQuote::Double);
                i += 1;
            }
            (None, '\'') if chars.get(i..i + 3) == Some(&['\'', '\'', '\'']) => {
                state = Some(TomlQuote::MultiSingle);
                i += 3;
            }
            (None, '\'') => {
                state = Some(TomlQuote::Single);
                i += 1;
            }
            (Some(TomlQuote::Single), '\'') => {
                state = None;
                i += 1;
            }
            (Some(TomlQuote::Single), '\n') => {
                line += 1;
                state = None;
                i += 1;
            }
            (Some(TomlQuote::Double | TomlQuote::MultiDouble), '\\') => {
                if chars.get(i + 1) == Some(&'\n') {
                    line += 1;
                }
                i += 2;
            }
            (Some(TomlQuote::Double), '"') => {
                state = None;
                i += 1;
            }
            (Some(TomlQuote::Double), '\n') => {
                line += 1;
                state = None;
                i += 1;
            }
            (Some(TomlQuote::MultiSingle), '\'')
                if chars.get(i..i + 3) == Some(&['\'', '\'', '\'']) =>
            {
                let run = chars[i..].iter().take_while(|&&c| c == '\'').count().min(5);
                state = None;
                i += run;
            }
            (Some(TomlQuote::MultiDouble), '"')
                if chars.get(i..i + 3) == Some(&['"', '"', '"']) =>
            {
                let run = chars[i..].iter().take_while(|&&c| c == '"').count().min(5);
                state = None;
                i += run;
            }
            (Some(TomlQuote::MultiSingle | TomlQuote::MultiDouble), '\n') => {
                line += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }

    Ok(())
}

#[derive(Clone, Copy)]
enum Quote {
    Single,
    Double,
}

pub(crate) fn powershell_comments(path: &Path, text: &str) -> Result<(), String> {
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
                '#' => {
                    return Err(format!(
                        "GEN-CS-001: {} contains a PowerShell comment",
                        path.display()
                    ));
                }
                '<' if chars.peek() == Some(&'#') => {
                    return Err(format!(
                        "GEN-CS-001: {} contains a PowerShell comment",
                        path.display()
                    ));
                }
                _ => {}
            },
        }
    }

    Ok(())
}

pub(crate) fn shell_script_comments(relative_path: &Path, text: &str) -> Result<(), String> {
    if !scan(relative_path, text) {
        return Err(format!(
            "GEN-CS-001: {} contains a banned shell comment",
            relative_path.display()
        ));
    }

    if scan(relative_path, &format!("{text}\n# note\n")) {
        return Err(format!(
            "GEN-EP-007: {} is not scanned by .ast-grep/sgconfig.yml languageGlobs.bash",
            relative_path.display()
        ));
    }

    Ok(())
}

fn scan(relative_path: impl AsRef<Path>, text: &str) -> bool {
    let dir = tempfile::tempdir().expect("scratch directory is created");
    let root = dir.path();
    std::fs::create_dir_all(root.join(".ast-grep/rules")).expect("rule directory is created");

    for file in [
        ".ast-grep/sgconfig.yml",
        ".ast-grep/rules/no-comments-bash.yml",
        ".ast-grep/rules/no-comments-rust.yml",
        ".ast-grep/rules/no-comments-yaml.yml",
    ] {
        std::fs::copy(file, root.join(file)).expect("ast-grep config is copied");
    }

    let target = root.join(relative_path);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).expect("target directory is created");
    }
    std::fs::write(&target, text).expect("target file is written");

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
fn toml_comment_guard_rejects_full_and_inline_comments() {
    let sample = Path::new("sample.toml");
    let valid = "a = \"#value\"\nb = \"esc\\\"#ok\"\nc = 'a # b'\nd = \"\"\"\n# inside\n\"\"\"\ne = '''\n# inside\n'''\n";
    assert!(toml_comments(sample, valid).is_ok());

    for (case, expected_line) in [
        ("# heading\nkey = 1\n", ":1"),
        ("key = 1\n    # indented\n", ":2"),
        ("key = 1 # trailing\n", ":1"),
        ("key = \"a\\\\\" # after escaped backslash\n", ":1"),
        ("key = '''\n# ok\n''' # trailing\n", ":3"),
    ] {
        let error = toml_comments(sample, case).unwrap_err();
        assert!(error.contains("sample.toml"), "{error}");
        assert!(error.contains(expected_line), "{error}");
    }
}

#[test]
fn powershell_comment_guard_rejects_line_and_block_comments() {
    let sample = Path::new("sample.ps1");
    assert!(
        powershell_comments(
            sample,
            "$x = 'a#b'\n$y = 'it''s # ok'\nWrite-Host \"`\"#<#\"\n"
        )
        .is_ok()
    );

    for bad in [
        "# note\n$x = 1\n",
        "$x = 1\n    #requires -Version 5\n",
        "$x = 1 # trailing\n",
        "$x = 'a#b' # trailing\n",
        "$x = \"a``\" # trailing\n",
        "<# block #>\n",
        "$x = 1 <# inline block #>\n",
    ] {
        let error = powershell_comments(sample, bad).unwrap_err();
        assert!(error.contains("sample.ps1"), "{error}");
    }
}

#[test]
fn comment_ban_enforces_rust_yaml_and_bash_rules() {
    assert!(scan(
        "src/sample.rs",
        "fn main() { let _ = \"https://example.com\"; }\n"
    ));

    for bad in [
        "// line\nfn main() {}\n",
        "/// doc\nfn main() {}\n",
        "//! inner\nfn main() {}\n",
        "/* block */\nfn main() {}\n",
    ] {
        assert!(
            !scan("src/sample.rs", bad),
            "Rust comment must fail: {bad:?}"
        );
    }

    assert!(scan("compose.yaml", "key: \"#value\"\n"));

    for bad in ["# note\nkey: value\n", "key: value # trailing\n"] {
        assert!(
            !scan("compose.yaml", bad),
            "YAML comment must fail: {bad:?}"
        );
    }

    let sample_sh = Path::new("sample.sh");
    assert!(shell_script_comments(sample_sh, "#!/bin/sh\necho \"#value\"\n").is_ok());

    for bad in [
        "#!/bin/sh\n# note\necho ok\n",
        "#!/bin/sh\necho ok # trailing\n",
    ] {
        let error = shell_script_comments(sample_sh, bad).unwrap_err();
        assert!(error.contains("GEN-CS-001"), "{error}");
        assert!(error.contains("sample.sh"), "{error}");
    }

    let unlisted = Path::new("scripts/unlisted");
    let error = shell_script_comments(unlisted, "#!/usr/bin/env bash\necho ok\n").unwrap_err();
    assert!(error.contains("GEN-EP-007"), "{error}");
    assert!(error.contains("scripts/unlisted"), "{error}");
    assert!(error.contains(".ast-grep/sgconfig.yml"), "{error}");
}
