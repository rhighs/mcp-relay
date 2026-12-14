use std::collections::BTreeMap;

use anyhow::Result;
use rmcp::transport::TokioChildProcess;

#[cfg(not(windows))]
const RUNTIME_ENV: &[&str] = &["PATH", "HOME", "TMPDIR", "LANG"];

#[cfg(windows)]
const RUNTIME_ENV: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
];

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub(super) fn spawn_stdio(
    command: &str,
    args: &[String],
    variables: &BTreeMap<String, String>,
) -> Result<TokioChildProcess> {
    #[cfg(windows)]
    let mut process = {
        let mut process = tokio::process::Command::new(resolve(
            command,
            std::env::var_os("PATH").as_deref(),
            std::env::var_os("PATHEXT").as_deref(),
        ));
        process.creation_flags(CREATE_NO_WINDOW);
        process
    };

    #[cfg(not(windows))]
    let mut process = tokio::process::Command::new(command);

    process.args(args).kill_on_drop(true).env_clear();

    for key in RUNTIME_ENV {
        if let Some(value) = std::env::var_os(key) {
            process.env(key, value);
        }
    }

    for (key, value) in variables {
        process.env(key, value);
    }

    let (transport, _) = TokioChildProcess::builder(process)
        .stderr(std::process::Stdio::null())
        .spawn()?;

    Ok(transport)
}

#[cfg(windows)]
fn resolve(
    command: &str,
    path: Option<&std::ffi::OsStr>,
    pathext: Option<&std::ffi::OsStr>,
) -> std::path::PathBuf {
    let pathext: Vec<String> = pathext
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .filter(|ext| !ext.is_empty())
        .map(str::to_owned)
        .collect();

    let exts: Vec<String> = match std::path::Path::new(command)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
    {
        Some(ext)
            if pathext
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(&format!(".{ext}"))) =>
        {
            vec![String::new()]
        }
        Some(_) => std::iter::once(String::new()).chain(pathext).collect(),
        None => pathext,
    };

    let dirs: Vec<std::path::PathBuf> = if command.contains(['\\', '/']) {
        vec![std::path::PathBuf::new()]
    } else {
        path.map(|path| {
            std::env::split_paths(path)
                .filter(|dir| !dir.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default()
    };

    dirs.iter()
        .flat_map(|dir| {
            exts.iter()
                .map(move |ext| dir.join(format!("{command}{ext}")))
        })
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from(command))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn resolve_walks_path_in_pathext_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("tool.cmd"), b"").unwrap();
        std::fs::write(dir.path().join("tool.exe"), b"").unwrap();
        std::fs::write(dir.path().join("npx"), b"").unwrap();
        std::fs::write(dir.path().join("npx.cmd"), b"").unwrap();
        std::fs::write(dir.path().join("python3.12.exe"), b"").unwrap();
        std::fs::write(dir.path().join("my.tool.cmd"), b"").unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), b"").unwrap();

        let path = std::env::join_paths([dir.path()]).unwrap();

        assert_eq!(
            resolve("tool", Some(&path), Some(".EXE;.CMD".as_ref())),
            dir.path().join("tool.EXE")
        );
        assert_eq!(
            resolve("tool", Some(&path), Some(".CMD;.EXE".as_ref())),
            dir.path().join("tool.CMD")
        );
        assert_eq!(
            resolve("tool.cmd", Some(&path), None),
            dir.path().join("tool.cmd")
        );
        assert_eq!(
            resolve("npx", Some(&path), Some(".EXE;.CMD".as_ref())),
            dir.path().join("npx.CMD")
        );
        assert_eq!(
            resolve("python3.12", Some(&path), Some(".EXE;.CMD".as_ref())),
            dir.path().join("python3.12.EXE")
        );
        assert_eq!(
            resolve("my.tool", Some(&path), Some(".EXE;.CMD".as_ref())),
            dir.path().join("my.tool.CMD")
        );

        let leading_empty = std::ffi::OsString::from(format!(";{}", dir.path().display()));
        assert_eq!(
            resolve("Cargo.toml", Some(&leading_empty), None),
            dir.path().join("Cargo.toml")
        );

        let direct = dir.path().join("tool");
        assert_eq!(
            resolve(direct.to_str().unwrap(), None, None),
            direct.with_extension("EXE")
        );
        assert_eq!(
            resolve("missing", Some(&path), None),
            std::path::PathBuf::from("missing")
        );
    }
}
