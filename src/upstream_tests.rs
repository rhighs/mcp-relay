use super::*;

#[test]
fn modern_client_config_declares_no_capabilities_while_legacy_attaches_elicitation() {
    let modern = client_config();
    assert_eq!(modern.capabilities, ClientCapabilities::default());
    let legacy = UpstreamClient {
        info: modern,
        progress: Progress::default(),
        inbox: Inbox::default(),
    }
    .for_legacy();
    let elicitation = legacy.info.capabilities.elicitation.unwrap();
    assert!(elicitation.form.is_some());
    assert!(elicitation.url.is_some());
    assert_eq!(legacy.info.protocol_version, ProtocolVersion::V_2025_11_25);
}

#[test]
fn fallback_handles_legacy_errors_and_rejects_modern_ones() {
    assert!(fallback_to_legacy(
        &ClientInitializeError::ConnectionClosed("discover response".into())
    ));
    assert!(fallback_to_legacy(&ClientInitializeError::JsonRpcError(
        rmcp::ErrorData::method_not_found::<rmcp::model::PingRequestMethod>()
    )));
    assert!(!fallback_to_legacy(&ClientInitializeError::JsonRpcError(
        rmcp::ErrorData::new(ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY, "cap", None)
    )));
    assert!(!fallback_to_legacy(&ClientInitializeError::JsonRpcError(
        rmcp::ErrorData::new(ErrorCode::HEADER_MISMATCH, "header", None)
    )));
}

#[cfg(windows)]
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
