use pretty_assertions::assert_eq;
use tempfile::TempDir;

use super::ExecutableIdentity;
use super::executable_identity;
use super::managed_codex_bin;
use super::managed_codex_file_name;
use super::parse_codex_version;

#[test]
fn managed_codex_bin_uses_the_codex_plus_package_entrypoint() {
    let codex_home = TempDir::new().expect("temp codex home");
    let package_bin = codex_home
        .path()
        .join("packages/standalone/current/bin")
        .join(managed_codex_file_name());
    std::fs::create_dir_all(package_bin.parent().expect("package bin parent"))
        .expect("create package bin directory");
    std::fs::write(&package_bin, b"codex++").expect("write package entrypoint");
    let state = codex_home.path().join("app-server-daemon");
    std::fs::create_dir(&state).expect("create legacy daemon state");
    std::fs::write(state.join("app-server.stderr.log"), b"").expect("mark legacy installation");

    let managed_bin = managed_codex_bin(codex_home.path());

    assert_eq!(managed_bin, package_bin);
    assert!(managed_bin.is_file());
}

#[test]
fn parses_codex_cli_version_output() {
    assert_eq!(
        parse_codex_version("codex 1.2.3\n").expect("version"),
        "1.2.3"
    );
}

#[test]
fn rejects_malformed_codex_cli_version_output() {
    assert!(parse_codex_version("codex\n").is_err());
}

#[tokio::test]
async fn executable_identity_uses_path_and_binary_contents() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let executable = directory.path().join("codex");
    // Span multiple reads, including a partial final buffer, and preserve the
    // digest stored by older clients that hashed the complete file in memory.
    let mut bytes: Vec<u8> = (0..200_003).map(|index| (index % 251) as u8).collect();
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let large: Vec<u8> = (0..2 * super::PARALLEL_HASH_BUFFER_BYTES + 37)
        .map(|index| (index % 251) as u8)
        .collect();
    for contents in [
        &bytes[..],
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        &large[..],
        &[][..],
    ] {
        std::fs::write(&executable, contents).expect("write executable");
        assert_eq!(
            executable_identity(&executable).await.expect("identity"),
            ExecutableIdentity {
                digest: *blake3::hash(contents).as_bytes(),
                path_digest: Some(super::path_digest(
                    &std::fs::canonicalize(&executable).expect("canonical executable"),
                )),
            }
        );
    }
    let copy = directory.path().join("codex-copy");
    std::fs::copy(&executable, &copy).expect("copy executable");
    let identity = executable_identity(&executable).await.expect("identity");
    let copy_identity = executable_identity(&copy).await.expect("copy identity");
    assert_ne!(identity, copy_identity);
    assert!(identity.same_contents(&copy_identity));
    std::fs::write(&executable, &bytes).expect("write executable");
    let old = executable_identity(&executable).await.expect("identity");
    bytes[100_000] ^= 1;
    std::fs::write(&executable, bytes).expect("replace executable");
    assert_ne!(
        executable_identity(&executable)
            .await
            .expect("new identity"),
        old
    );
}
