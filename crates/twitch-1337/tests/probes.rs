//! Exercise one-shot commands in separate processes with disposable data and trust roots.
#![expect(
    clippy::disallowed_methods,
    reason = "seed disposable probe fixtures, including deliberately malformed files"
)]

use std::fs;
use std::path::Path;
use std::process::Command;

use twitch_1337_web::routes::health::{BUILD_NUM, GIT_SHA_FULL};

// Self-signed test CA. No private key or host trust store needed.
const CA: &str = "-----BEGIN CERTIFICATE-----
MIIBajCCARCgAwIBAgIUNt18wcuEzCNE+YR4Vp/oAF2oj10wCgYIKoZIzj0EAwIw
GjEYMBYGA1UEAwwPb2ZmbGluZSBmaXh0dXJlMCAXDTI2MTIyMTE3MTI0MVoYDzIx
MjYxMTI3MTcxMjQxWjAaMRgwFgYDVQQDDA9vZmZsaW5lIGZpeHR1cmUwWTATBgcq
hkjOPQIBBggqhkjOPQMBBwNCAASvcDwL7rwQi7aRtqX4nqsVHr4UGC0WkBLD/Hyf
O/cMLycx9rFT8s/xGyPgI9yKrTZ8m3p0iKeBfDGMI5DOj+kVozIwMDAdBgNVHQ4E
FgQU7LbzumlW63zp4w9d2PMZZX5kCtIwDwYDVR0TAQH/BAUwAwEB/zAKBggqhkjO
PQQDAgNIADBFAiEA6V8Pm+nCuaqSvzOmR6P4lO6xZbLQHKwhJ2wO0Zoce0MCIG8Y
3h4RF19KjNrw1LQzVkS/N9m1D/x7dl0pmMektoDT
-----END CERTIFICATE-----
";

fn probe(dir: &Path, flag: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_twitch-1337"));
    cmd.arg(flag)
        .env("DATA_DIR", dir)
        .env_remove("SSL_CERT_DIR")
        .env("SSL_CERT_FILE", dir.join("ca.pem"));
    cmd
}

#[test]
fn disabled_web_skips_http_and_ca_but_self_check_requires_usable_roots() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    fs::write(
        dir.join("config.toml"),
        include_str!("../config.toml.example"),
    )
    .unwrap();
    assert!(
        probe(dir, "--healthcheck")
            .output()
            .unwrap()
            .status
            .success()
    );
    let mut check = probe(dir, "--self-check");
    assert!(!check.output().unwrap().status.success());
    fs::write(
        dir.join("ca.pem"),
        "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    assert!(!check.output().unwrap().status.success());
    fs::write(dir.join("ca.pem"), CA).unwrap();
    let output = check.output().unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn self_check_reports_identity_and_leaves_existing_files_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let config = format!(
        "{}\n[web]\nenabled = true\nbind_addr = '127.0.0.1:0'\npublic_url = 'https://example.org'\nsession_secret = '{}'",
        include_str!("../config.toml.example"),
        "ab".repeat(32)
    );
    let files = [
        ("config.toml", config.as_str()),
        ("ca.pem", CA),
        ("settings.ron", "not valid RON"),
        ("token.ron.tmp", "do not sweep"),
        ("probe", "do not replace"),
    ];
    for (name, data) in files {
        fs::write(dir.join(name), data).unwrap();
    }
    let output = probe(dir, "--self-check").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains(BUILD_NUM) && stdout.contains(GIT_SHA_FULL));
    assert_eq!(fs::read_dir(dir).unwrap().count(), files.len());
    for (name, data) in files {
        assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), data);
    }
}

#[test]
fn probes_reject_bad_config_without_echoing_values() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    fs::write(dir.join("ca.pem"), CA).unwrap();
    for invalid in [
        "client_secret = 'secret-marker",
        "[github]\nrepo = 'secret-marker'\napp_id = 1\nprivate_key = 'bad'",
    ] {
        let config = format!("{}\n{invalid}", include_str!("../config.toml.example"));
        fs::write(dir.join("config.toml"), config).unwrap();
        for flag in ["--self-check", "--healthcheck"] {
            let output = probe(dir, flag).output().unwrap();
            assert_eq!(output.status.code(), Some(1));
            for stream in [output.stdout, output.stderr] {
                assert!(!String::from_utf8_lossy(&stream).contains("secret-marker"));
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn self_check_fails_on_read_only_data() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::os::unix::process::CommandExt as _;

    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    fs::write(
        dir.join("config.toml"),
        include_str!("../config.toml.example"),
    )
    .unwrap();
    fs::write(dir.join("ca.pem"), CA).unwrap();
    let mut check = probe(dir, "--self-check");
    if dir.metadata().unwrap().uid() == 0 {
        // Root bypasses directory write permissions.
        check.uid(65532);
        for name in ["config.toml", "ca.pem"] {
            fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o644)).unwrap();
        }
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
    let result = check.output();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    let output = result.unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("DATA_DIR"));
}
