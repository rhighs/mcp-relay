use super::*;

#[tokio::test]
async fn file_storage_rejects_vault_key_file() {
    let directory = tempfile::tempdir().unwrap();
    let key = directory.path().join("key");

    let error = Vault::open(directory.path(), Credentials::File, Some(&key))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("--vault-key-file"));
}

#[tokio::test]
async fn fingerprints_and_self_writes_track_per_upstream_changes_in_both_backends() {
    let directory = tempfile::tempdir().unwrap();
    let key = directory.path().join("key");
    keygen(&key).await.unwrap();

    let file_dir = directory.path().join("file");
    let enc_dir = directory.path().join("enc");
    for (home, storage, key_file) in [
        (file_dir.as_path(), Credentials::File, None),
        (enc_dir.as_path(), Credentials::Vault, Some(key.as_path())),
    ] {
        let daemon = Vault::open(home, storage, key_file).await.unwrap();
        let external = Vault::open(home, storage, key_file).await.unwrap();
        let names = BTreeSet::from(["alpha".to_owned(), "beta".to_owned()]);

        let empty = daemon.fingerprints(&names).await.unwrap();
        assert!(
            empty.entries.is_empty() && empty.headers.is_empty() && empty.unreadable.is_empty()
        );

        external.write("alpha", "alpha|b", b"tok-1").await.unwrap();
        external.write("beta", "beta|b", b"tok-beta").await.unwrap();
        let first = daemon.fingerprints(&names).await.unwrap();
        assert_eq!(first.entries.len(), 2);
        assert!(first.unreadable.is_empty());
        assert!(!daemon.consume_self_write("alpha", &first.entries["alpha"]));

        external.write("alpha", "alpha|b", b"tok-2").await.unwrap();
        let rotated = daemon.fingerprints(&names).await.unwrap();
        assert_ne!(rotated.entries["alpha"], first.entries["alpha"]);
        assert_eq!(rotated.entries["beta"], first.entries["beta"]);

        let headers = BTreeMap::from([("X-Api-Key".to_owned(), "hdr-1".to_owned())]);
        external
            .write_headers("alpha", "alpha|b", &headers)
            .await
            .unwrap();
        let with_headers = daemon.fingerprints(&names).await.unwrap();
        assert!(rotated.invalidated(&with_headers, "alpha", &daemon));
        assert!(!rotated.invalidated(&with_headers, "beta", &daemon));

        daemon
            .write_json(
                "alpha",
                "alpha|b",
                &serde_json::json!({"access_token": "refreshed"}),
            )
            .await
            .unwrap();
        let refreshed = daemon.fingerprints(&names).await.unwrap();
        assert_ne!(refreshed.entries["alpha"], with_headers.entries["alpha"]);
        assert!(!with_headers.invalidated(&refreshed, "alpha", &daemon));
        assert!(!daemon.consume_self_write("alpha", &refreshed.entries["alpha"]));

        daemon
            .write_json(
                "alpha",
                "alpha|b",
                &serde_json::json!({"access_token": "pending"}),
            )
            .await
            .unwrap();
        let before_remove = daemon.fingerprints(&names).await.unwrap();
        daemon.remove("alpha").await.unwrap();
        assert!(!daemon.consume_self_write("alpha", &before_remove.entries["alpha"]));

        let after_remove = daemon.fingerprints(&names).await.unwrap();
        assert!(!after_remove.entries.contains_key("alpha"));
        assert!(!after_remove.headers.contains_key("alpha"));
        assert_eq!(after_remove.entries["beta"], first.entries["beta"]);
    }
}

#[tokio::test]
async fn secret_headers_are_domain_separated_and_preserved_by_remove_primary() {
    let directory = tempfile::tempdir().unwrap();
    let key = directory.path().join("key");
    keygen(&key).await.unwrap();

    let file_dir = directory.path().join("file");
    let enc_dir = directory.path().join("enc");
    for (home, storage, key_file) in [
        (file_dir.as_path(), Credentials::File, None),
        (enc_dir.as_path(), Credentials::Vault, Some(key.as_path())),
    ] {
        let vault = Vault::open(home, storage, key_file).await.unwrap();
        let binding = "api|binding";
        let headers = BTreeMap::from([
            ("X-Api-Key".to_owned(), "header-secret-1".to_owned()),
            ("X-Tenant".to_owned(), "tenant-secret".to_owned()),
        ]);

        vault.write("api", binding, b"bearer-token").await.unwrap();
        vault.write_headers("api", binding, &headers).await.unwrap();

        assert_eq!(
            vault
                .read_string("api", binding)
                .await
                .unwrap()
                .unwrap()
                .as_slice(),
            b"bearer-token"
        );
        assert_eq!(
            vault.read_headers("api", binding).await.unwrap(),
            Some(headers.clone())
        );

        vault
            .write_json("api", binding, &serde_json::json!({"client_id": "cid"}))
            .await
            .unwrap();
        assert_eq!(
            vault.read_headers("api", binding).await.unwrap(),
            Some(headers.clone())
        );

        vault.remove_primary("api").await.unwrap();
        assert!(vault.read_json("api", binding).await.unwrap().is_none());
        assert_eq!(
            vault.read_headers("api", binding).await.unwrap(),
            Some(headers.clone())
        );

        vault.write("api", binding, b"bearer-2").await.unwrap();
        vault.remove("api").await.unwrap();
        assert!(vault.read_string("api", binding).await.unwrap().is_none());
        assert!(vault.read_headers("api", binding).await.unwrap().is_none());
    }

    let enc_vault = Vault::open(&enc_dir, Credentials::Vault, Some(&key))
        .await
        .unwrap();
    enc_vault
        .write("swap", "swap|b", b"{\"X-Api-Key\":\"forged\"}")
        .await
        .unwrap();
    tokio::fs::copy(
        enc_dir.join("vault/swap.enc"),
        enc_dir.join("vault/swap.headers.enc"),
    )
    .await
    .unwrap();
    assert!(
        enc_vault.read_headers("swap", "swap|b").await.is_err(),
        "primary ciphertext must not decrypt under the headers AAD domain"
    );

    let enc_headers = enc_dir.join("vault/only-hdr.headers.enc");
    enc_vault
        .write_headers(
            "only-hdr",
            "only-hdr|b",
            &BTreeMap::from([("X-Key".to_owned(), "secret-val".to_owned())]),
        )
        .await
        .unwrap();
    assert!(enc_headers.is_file());
    assert!(has_encrypted_entries(&enc_dir).unwrap());
    let raw = tokio::fs::read(&enc_headers).await.unwrap();
    assert!(!String::from_utf8_lossy(&raw).contains("secret-val"));

    let file_vault = Vault::open(&file_dir, Credentials::File, None)
        .await
        .unwrap();
    crate::storage::write_private(
        &file_dir.join(CREDENTIALS_FILE),
        b"{\"bad.headers\": {\"X-Key\": 123}}\n",
    )
    .await
    .unwrap();
    let err = file_vault.read_headers("bad", "bad|b").await.unwrap_err();
    assert!(err.to_string().contains("invalid secret headers"));
}

#[tokio::test]
async fn encrypted_fingerprints_isolates_unreadable_entries_from_healthy_upstreams() {
    let directory = tempfile::tempdir().unwrap();
    let key_path = directory.path().join("key");
    keygen(&key_path).await.unwrap();

    let vault = encrypted::EncryptedVault::open(directory.path(), Some(&key_path))
        .await
        .unwrap();
    vault
        .write("beta", "beta|b", b"tok-beta", None)
        .await
        .unwrap();
    std::fs::create_dir(directory.path().join("vault/alpha.enc")).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        vault
            .write("gamma", "gamma|b", b"tok-gamma", None)
            .await
            .unwrap();
        std::fs::set_permissions(
            directory.path().join("vault/gamma.enc"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
    }

    let names = BTreeSet::from(["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()]);
    let result = vault.fingerprints(&names).await.unwrap();
    assert!(result.entries.contains_key("beta"));
    assert!(!result.entries.contains_key("alpha"));
    assert!(result.unreadable.contains("alpha"));

    #[cfg(unix)]
    {
        assert!(!result.entries.contains_key("gamma"));
        assert!(result.unreadable.contains("gamma"));
    }
}
