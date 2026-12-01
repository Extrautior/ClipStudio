use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::manifest::{AssetSpec, Manifest};
use crate::{run, sign, util};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "release-tool-test-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> PathBuf {
    fs::write(path, bytes).expect("write file");
    path.to_path_buf()
}

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[test]
fn manifest_is_deterministic_and_key_ordered() {
    let tmp = TempDir::new("manifest");
    let installer = write_file(&tmp.join("NoiseToggle-1.2.3-x64-Update.exe"), b"installer");
    let setup = write_file(&tmp.join("NoiseToggle-1.2.3-x64-Setup.exe"), b"setup-bytes");

    let assets = vec![
        AssetSpec {
            kind: "update-installer".to_owned(),
            path: installer.clone(),
        },
        AssetSpec {
            kind: "full-installer".to_owned(),
            path: setup.clone(),
        },
    ];
    let document = crate::manifest::build(
        "noisetoggle",
        "Extrautior/NoiseToggle",
        "1.2.3",
        &assets,
        "2026-12-01T00:00:00Z",
    )
    .expect("build manifest");

    assert_eq!(document.schema, 1);
    assert_eq!(document.version, "1.2.3");
    assert_eq!(document.tag, "v1.2.3");
    assert_eq!(document.assets.len(), 2);

    let bytes = document.to_json_bytes().expect("json");
    assert!(bytes.ends_with(b"\n"));
    let text = String::from_utf8(bytes.clone()).expect("utf8");
    assert!(text.contains("\n  \"schema\": 1,"), "{text}");

    let top_level = [
        "\"schema\"",
        "\"app\"",
        "\"version\"",
        "\"tag\"",
        "\"repository\"",
        "\"published\"",
        "\"assets\"",
    ];
    let mut previous = 0;
    for key in top_level {
        let position = text.find(key).expect(key);
        assert!(position >= previous, "{key} out of order");
        previous = position;
    }
    let asset_keys = ["\"kind\"", "\"arch\"", "\"name\"", "\"size\"", "\"sha256\""];
    let mut previous = 0;
    for key in asset_keys {
        let position = text.find(key).expect(key);
        assert!(position >= previous, "{key} out of order");
        previous = position;
    }

    let parsed: Manifest = serde_json::from_slice(&bytes).expect("parse back");
    assert_eq!(parsed, document);
    assert_eq!(parsed.assets[0].arch, "x64");
    assert_eq!(parsed.assets[0].name, "NoiseToggle-1.2.3-x64-Update.exe");
    assert_eq!(parsed.assets[0].size, 9);
    assert_eq!(
        parsed.assets[0].sha256,
        util::sha256_file_hex(&installer).expect("sha")
    );
    assert_eq!(bytes, document.to_json_bytes().expect("json again"));
}

#[test]
fn cli_manifest_sign_verify_round_trip() {
    let tmp = TempDir::new("roundtrip");
    let asset = write_file(&tmp.join("NoiseToggle-1.0.0-x64-Update.exe"), b"payload");
    let manifest_path = tmp.join("update-manifest.json");
    let signature_path = tmp.join("update-manifest.json.sig");

    run(&args(&[
        "manifest",
        "--app",
        "noisetoggle",
        "--repo",
        "Extrautior/NoiseToggle",
        "--version",
        "1.0.0",
        "--asset",
        &format!("update-installer={}", asset.display()),
        "--out",
        &manifest_path.display().to_string(),
    ]))
    .expect("manifest command");

    let (key, _seed, public) = sign::generate();
    crate::sign_manifest_file(&manifest_path, &signature_path, &key).expect("sign");

    let verify_args = args(&[
        "verify",
        "--manifest",
        &manifest_path.display().to_string(),
        "--sig",
        &signature_path.display().to_string(),
        "--public-key",
        &public,
    ]);
    run(&verify_args).expect("verify command");

    // A modified manifest must no longer verify.
    fs::write(&manifest_path, b"tampered").expect("tamper");
    assert!(run(&verify_args).is_err());

    // Signing without a key in the environment must fail, not print anything.
    assert!(sign::key_from_env_value(None).is_err());
}

#[test]
fn keygen_creates_new_files_and_refuses_overwrite() {
    let tmp = TempDir::new("keygen");
    let private_path = tmp.join("private.b64");
    let public_path = tmp.join("public.b64");
    let keygen_args = args(&[
        "keygen",
        "--private-out",
        &private_path.display().to_string(),
        "--public-out",
        &public_path.display().to_string(),
    ]);

    run(&keygen_args).expect("keygen");
    let seed_text = fs::read_to_string(&private_path).expect("private");
    let seed = util::decode_32(&seed_text, "seed").expect("seed");
    let public_text = fs::read_to_string(&public_path)
        .expect("public")
        .trim()
        .to_owned();
    assert_eq!(sign::public_b64(&sign::from_seed(seed)), public_text);

    let before = fs::read(&private_path).expect("private bytes");
    assert!(run(&keygen_args).is_err(), "must not overwrite");
    assert_eq!(fs::read(&private_path).expect("private bytes"), before);
}

#[test]
fn sha256sums_format() {
    let tmp = TempDir::new("sums");
    let first = write_file(&tmp.join("a.bin"), b"abc");
    let second = write_file(&tmp.join("b.bin"), b"def");
    let out = tmp.join("SHA256SUMS.txt");

    run(&args(&[
        "sha256sums",
        "--out",
        &out.display().to_string(),
        &first.display().to_string(),
        &second.display().to_string(),
    ]))
    .expect("sha256sums");

    let expected = format!(
        "{}  a.bin\n{}  b.bin\n",
        util::sha256_file_hex(&first).expect("hash"),
        util::sha256_file_hex(&second).expect("hash")
    );
    assert_eq!(fs::read_to_string(&out).expect("sums"), expected);
}

#[test]
fn invalid_inputs_are_rejected() {
    let tmp = TempDir::new("invalid");
    let asset = write_file(&tmp.join("payload.bin"), b"payload");
    let out = tmp.join("manifest.json");
    let out_text = out.display().to_string();
    let asset_arg = format!("update-installer={}", asset.display());

    // Bad repository.
    assert!(
        run(&args(&[
            "manifest",
            "--app",
            "noisetoggle",
            "--repo",
            "NoSlash",
            "--version",
            "1.0.0",
            "--asset",
            &asset_arg,
            "--out",
            &out_text,
        ]))
        .is_err()
    );
    // Bad version.
    assert!(
        run(&args(&[
            "manifest",
            "--app",
            "noisetoggle",
            "--repo",
            "Extrautior/NoiseToggle",
            "--version",
            "not-a-version",
            "--asset",
            &asset_arg,
            "--out",
            &out_text,
        ]))
        .is_err()
    );
    // Missing asset file.
    assert!(
        run(&args(&[
            "manifest",
            "--app",
            "noisetoggle",
            "--repo",
            "Extrautior/NoiseToggle",
            "--version",
            "1.0.0",
            "--asset",
            "update-installer=/does/not/exist.exe",
            "--out",
            &out_text,
        ]))
        .is_err()
    );
    // Malformed asset argument.
    assert!(AssetSpec::parse("no-equals").is_err());
    // Unknown option.
    assert!(run(&args(&["pubkey", "--wat", "x"])).is_err());
    // Unknown command.
    assert!(run(&args(&["frobnicate"])).is_err());
}
