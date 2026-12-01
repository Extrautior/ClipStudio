//! End-to-end tests against a tiny in-process HTTP server.
//!
//! Compiled only with the `test-endpoints` feature so the loopback endpoint
//! override can never exist in a release build.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use semver::Version;

use crate::{
    CheckOutcome, InstallMode, MANIFEST_ASSET, MANIFEST_SIGNATURE_ASSET, MAX_MANIFEST_BYTES,
    MAX_PACKAGE_BYTES, MAX_RELEASE_JSON, Preferences, ReleaseInfo, Schedule, State,
    TestEndpointGuard, UpdateController, UpdateStatus, UpdaterConfig, check_latest,
    download_verified, launch_installer, set_test_endpoints, verify_package,
};

const PUB_SEED: [u8; 32] = [7_u8; 32];
const OTHER_SEED: [u8; 32] = [9_u8; 32];

fn signing_key(seed: [u8; 32]) -> SigningKey {
    SigningKey::from_bytes(&seed)
}

fn public_b64(seed: [u8; 32]) -> String {
    STANDARD.encode(signing_key(seed).verifying_key().to_bytes())
}

fn sign_b64(seed: [u8; 32], bytes: &[u8]) -> String {
    STANDARD.encode(signing_key(seed).sign(bytes).to_bytes())
}

fn asset_name(version: &Version) -> String {
    format!("TestApp-{version}-x64-Update.exe")
}

// ---------------------------------------------------------------------------
// Mock HTTP server
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Reply {
    status: u16,
    body: Vec<u8>,
    headers: Vec<(String, String)>,
    etag: Option<String>,
    truncate: bool,
    redirect: Option<String>,
}

impl Reply {
    fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            body: body.into(),
            ..Self::default()
        }
    }

    fn status(status: u16) -> Self {
        Self {
            status,
            ..Self::default()
        }
    }

    fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    fn etag(mut self, tag: &str) -> Self {
        self.etag = Some(tag.to_owned());
        self
    }

    fn truncated(mut self) -> Self {
        self.truncate = true;
        self
    }

    fn redirect_to(mut self, location: &str) -> Self {
        self.status = 302;
        self.redirect = Some(location.to_owned());
        self
    }
}

struct MockServer {
    base: String,
    routes: Arc<Mutex<HashMap<String, Reply>>>,
    hits: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock server");
        listener
            .set_nonblocking(true)
            .expect("non-blocking listener");
        let address = listener.local_addr().expect("local addr");
        let routes = Arc::new(Mutex::new(HashMap::<String, Reply>::new()));
        let hits = Arc::new(Mutex::new(Vec::<String>::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let handle = {
            let routes = Arc::clone(&routes);
            let hits = Arc::clone(&hits);
            let shutdown = Arc::clone(&shutdown);
            thread::spawn(move || {
                while !shutdown.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => serve(stream, &routes, &hits),
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        Self {
            base: format!("http://{address}"),
            routes,
            hits,
            shutdown,
            handle: Some(handle),
        }
    }

    fn set(&self, path: &str, reply: Reply) {
        self.routes
            .lock()
            .expect("routes lock")
            .insert(path.to_owned(), reply);
    }

    fn hits(&self) -> usize {
        self.hits.lock().expect("hits lock").len()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve(mut stream: TcpStream, routes: &Mutex<HashMap<String, Reply>>, hits: &Mutex<Vec<String>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) => {
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n")
                    || request.len() > 64 * 1024
                {
                    break;
                }
            }
            Err(_) => return,
        }
    }

    let text = String::from_utf8_lossy(&request);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let path = target.split('?').next().unwrap_or_default();
    hits.lock().expect("hits lock").push(path.to_owned());

    if method != "GET" {
        write_reply(&mut stream, &Reply::status(405), None);
        return;
    }

    let mut if_none_match = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("if-none-match")
        {
            if_none_match = Some(value.trim().to_owned());
        }
    }

    let reply = routes
        .lock()
        .expect("routes lock")
        .get(path)
        .cloned()
        .unwrap_or_else(|| Reply::status(404));

    if let Some(etag) = &reply.etag
        && if_none_match.as_deref() == Some(etag.as_str())
    {
        let mut not_modified = Reply::status(304);
        not_modified.etag = Some(etag.clone());
        write_reply(&mut stream, &not_modified, Some(0));
        return;
    }

    write_reply(&mut stream, &reply, None);
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        302 => "Found",
        304 => "Not Modified",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Status",
    }
}

fn write_reply(stream: &mut TcpStream, reply: &Reply, forced_length: Option<usize>) {
    let mut head = format!("HTTP/1.1 {} {}\r\n", reply.status, reason(reply.status));
    if let Some(location) = &reply.redirect {
        head.push_str(&format!("Location: {location}\r\n"));
    }
    if let Some(etag) = &reply.etag {
        head.push_str(&format!("ETag: {etag}\r\n"));
    }
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    let length = forced_length.unwrap_or(if reply.truncate {
        reply.body.len() + 50
    } else {
        reply.body.len()
    });
    head.push_str(&format!(
        "Content-Length: {length}\r\nConnection: close\r\n\r\n"
    ));
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&reply.body);
    let _ = stream.flush();
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "app-update-it-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[allow(dead_code)]
struct Fixture {
    guard: TestEndpointGuard,
    server: MockServer,
    tmp: TempDir,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let server = MockServer::start();
        let guard = set_test_endpoints(server.base.clone(), server.base.clone());
        Self {
            guard,
            server,
            tmp: TempDir::new(tag),
        }
    }

    fn config(&self, seed: [u8; 32], current: Version) -> UpdaterConfig {
        UpdaterConfig {
            app_id: "testapp",
            app_name: "Test App",
            owner: "owner",
            repo: "repo",
            current_version: current,
            public_key_b64: Box::leak(public_b64(seed).into_boxed_str()),
            update_asset: asset_name,
            state_dir: self.tmp.path().join("state"),
        }
    }
}

struct Release {
    tag: String,
    manifest: Vec<u8>,
    sig: String,
    asset: String,
    package: Vec<u8>,
}

fn make_release(
    app: &str,
    repository: &str,
    version: &Version,
    seed: [u8; 32],
    package: Vec<u8>,
) -> Release {
    let tag = format!("v{version}");
    let asset = asset_name(version);
    let sha256 = crate::verify::sha256_hex(&package);
    let manifest = serde_json::json!({
        "schema": 1,
        "app": app,
        "version": version.to_string(),
        "tag": tag,
        "repository": repository,
        "published": "2026-12-01T00:00:00Z",
        "assets": [{
            "kind": "update-installer",
            "arch": "x64",
            "name": asset,
            "size": package.len(),
            "sha256": sha256,
        }],
    });
    let manifest = serde_json::to_vec(&manifest).expect("manifest json");
    let sig = sign_b64(seed, &manifest);
    Release {
        tag,
        manifest,
        sig,
        asset,
        package,
    }
}

fn mutate_manifest(release: &mut Release, edit: impl FnOnce(&mut serde_json::Value)) {
    let mut value: serde_json::Value =
        serde_json::from_slice(&release.manifest).expect("manifest value");
    edit(&mut value);
    let bytes = serde_json::to_vec(&value).expect("manifest bytes");
    release.sig = sign_b64(PUB_SEED, &bytes);
    release.manifest = bytes;
}

fn release_json(
    tag: &str,
    html_url: &str,
    prerelease: bool,
    draft: bool,
    body: &str,
    assets: &[(String, u64)],
) -> Vec<u8> {
    let assets: Vec<serde_json::Value> = assets
        .iter()
        .map(|(name, size)| serde_json::json!({ "name": name, "size": size }))
        .collect();
    serde_json::json!({
        "tag_name": tag,
        "name": tag,
        "body": body,
        "html_url": html_url,
        "draft": draft,
        "prerelease": prerelease,
        "published_at": "2026-12-01T00:00:00Z",
        "assets": assets,
    })
    .to_string()
    .into_bytes()
}

fn standard_release(package: &[u8]) -> (Release, Vec<u8>) {
    let version = Version::new(1, 2, 0);
    let html_url = format!("https://github.com/owner/repo/releases/tag/v{version}");
    let release = make_release(
        "testapp",
        "owner/repo",
        &version,
        PUB_SEED,
        package.to_vec(),
    );
    let json = release_json(
        &release.tag,
        &html_url,
        false,
        false,
        "release notes",
        &[
            (MANIFEST_ASSET.to_owned(), release.manifest.len() as u64),
            (
                MANIFEST_SIGNATURE_ASSET.to_owned(),
                release.sig.len() as u64,
            ),
            (release.asset.clone(), release.package.len() as u64),
        ],
    );
    (release, json)
}

fn host_release(server: &MockServer, release: &Release, json: Vec<u8>, etag: Option<&str>) {
    let mut api = Reply::ok(json);
    if let Some(tag) = etag {
        api = api.etag(tag);
    }
    server.set("/repos/owner/repo/releases/latest", api);
    server.set(
        &format!("/{}/{}", release.tag, MANIFEST_ASSET),
        Reply::ok(release.manifest.clone()),
    );
    server.set(
        &format!("/{}/{}", release.tag, MANIFEST_SIGNATURE_ASSET),
        Reply::ok(release.sig.as_bytes().to_vec()),
    );
    server.set(
        &format!("/{}/{}", release.tag, release.asset),
        Reply::ok(release.package.clone()),
    );
}

fn apply(fixture: &Fixture, release: &Release) {
    let json = release_json(
        &release.tag,
        &format!("https://github.com/owner/repo/releases/tag/{}", release.tag),
        false,
        false,
        "notes",
        &[
            (MANIFEST_ASSET.to_owned(), release.manifest.len() as u64),
            (
                MANIFEST_SIGNATURE_ASSET.to_owned(),
                release.sig.len() as u64,
            ),
            (release.asset.clone(), release.package.len() as u64),
        ],
    );
    host_release(&fixture.server, release, json, None);
}

// ---------------------------------------------------------------------------
// Check / validation tests
// ---------------------------------------------------------------------------

#[test]
fn valid_update_is_available_and_downloads() {
    let fixture = Fixture::new("valid");
    let (release, json) = standard_release(b"hello signed update");
    host_release(&fixture.server, &release, json, Some("\"etag-1\""));

    let cfg = fixture.config(PUB_SEED, Version::new(1, 0, 0));
    let mut state = State::default();
    let outcome = check_latest(&cfg, &mut state, false).expect("check succeeds");
    let CheckOutcome::Available(info) = outcome else {
        panic!("expected Available, got {outcome:?}");
    };
    assert_eq!(info.version, Version::new(1, 2, 0));
    assert_eq!(info.tag, "v1.2.0");
    assert_eq!(info.asset_name, asset_name(&Version::new(1, 2, 0)));
    assert_eq!(info.size, release.package.len() as u64);
    assert!(info.notes.contains("release notes"));
    assert_eq!(state.consecutive_failures, 0);
    assert_eq!(state.cached_latest.as_ref(), Some(&info));
    assert!(state.etag.is_some());

    let cancel = AtomicBool::new(false);
    let mut progress = Vec::new();
    let path = download_verified(
        &cfg,
        &info,
        |received, total| progress.push((received, total)),
        &cancel,
    )
    .expect("download");
    assert_eq!(fs::read(&path).expect("package"), release.package);
    verify_package(&path, &info).expect("verify package");
    assert_eq!(progress.last().copied(), Some((info.size, info.size)));
    assert!(
        !cfg.downloads_dir()
            .join(format!("{}.partial", info.asset_name))
            .exists()
    );
}

#[test]
fn not_modified_is_reported_via_etag() {
    let fixture = Fixture::new("etag");
    let (release, json) = standard_release(b"payload");
    host_release(&fixture.server, &release, json, Some("\"abc\""));

    let cfg = fixture.config(PUB_SEED, Version::new(1, 0, 0));
    let mut state = State::default();
    assert!(matches!(
        check_latest(&cfg, &mut state, false).expect("first check"),
        CheckOutcome::Available(_)
    ));

    let outcome = check_latest(&cfg, &mut state, false).expect("second check");
    assert!(
        matches!(outcome, CheckOutcome::NotModified { .. }),
        "{outcome:?}"
    );
}

#[test]
fn bad_signature_is_rejected() {
    let fixture = Fixture::new("badsig");
    let (mut release, _) = standard_release(b"payload");
    release.sig = sign_b64(PUB_SEED, b"not the manifest");
    apply(&fixture, &release);

    let error = check_latest(
        &fixture.config(PUB_SEED, Version::new(1, 0, 0)),
        &mut State::default(),
        false,
    )
    .expect_err("bad signature");
    assert_eq!(error.kind(), crate::ErrorKind::Signature);
}

#[test]
fn wrong_public_key_is_rejected() {
    let fixture = Fixture::new("wrongkey");
    let (release, json) = standard_release(b"payload");
    host_release(&fixture.server, &release, json, None);

    let error = check_latest(
        &fixture.config(OTHER_SEED, Version::new(1, 0, 0)),
        &mut State::default(),
        false,
    )
    .expect_err("wrong key");
    assert_eq!(error.kind(), crate::ErrorKind::Signature);
}

#[test]
fn manifest_content_is_validated() {
    type Edit = Box<dyn Fn(&mut serde_json::Value)>;
    let cases: Vec<(&str, Edit)> = vec![
        (
            "wrong app",
            Box::new(|value: &mut serde_json::Value| value["app"] = "other".into()),
        ),
        (
            "wrong repository",
            Box::new(|value: &mut serde_json::Value| value["repository"] = "evil/repo".into()),
        ),
        (
            "wrong version",
            Box::new(|value: &mut serde_json::Value| value["version"] = "1.3.0".into()),
        ),
        (
            "wrong tag",
            Box::new(|value: &mut serde_json::Value| value["tag"] = "v9.9.9".into()),
        ),
        (
            "wrong schema",
            Box::new(|value: &mut serde_json::Value| value["schema"] = 2.into()),
        ),
        (
            "wrong asset name",
            Box::new(|value: &mut serde_json::Value| {
                value["assets"][0]["name"] = "other.exe".into();
            }),
        ),
        (
            "wrong arch",
            Box::new(|value: &mut serde_json::Value| {
                value["assets"][0]["arch"] = "arm64".into();
            }),
        ),
        (
            "uppercase sha256",
            Box::new(|value: &mut serde_json::Value| {
                value["assets"][0]["sha256"] = "A".repeat(64).into();
            }),
        ),
        (
            "wrong kind",
            Box::new(|value: &mut serde_json::Value| {
                value["assets"][0]["kind"] = "full-installer".into();
            }),
        ),
    ];

    for (name, edit) in cases {
        let fixture = Fixture::new("manifest");
        let (mut release, _) = standard_release(b"payload");
        mutate_manifest(&mut release, edit);
        apply(&fixture, &release);
        let result = check_latest(
            &fixture.config(PUB_SEED, Version::new(1, 0, 0)),
            &mut State::default(),
            false,
        );
        let error = match result {
            Err(error) => error,
            Ok(outcome) => panic!("{name} should have failed, got {outcome:?}"),
        };
        assert_eq!(error.kind(), crate::ErrorKind::Protocol, "{name}: {error}");
    }
}

#[test]
fn oversized_asset_is_rejected() {
    let fixture = Fixture::new("bigasset");
    let (mut release, _) = standard_release(b"payload");
    mutate_manifest(&mut release, |value| {
        value["assets"][0]["size"] = (MAX_PACKAGE_BYTES + 1).into();
    });
    apply(&fixture, &release);
    let error = check_latest(
        &fixture.config(PUB_SEED, Version::new(1, 0, 0)),
        &mut State::default(),
        false,
    )
    .expect_err("oversized asset");
    assert_eq!(error.kind(), crate::ErrorKind::Oversize);
}

#[test]
fn equal_or_lower_version_is_up_to_date() {
    for version in [Version::new(1, 0, 0), Version::new(0, 9, 0)] {
        let fixture = Fixture::new("uptodate");
        let html_url = format!("https://github.com/owner/repo/releases/tag/v{version}");
        let release = make_release(
            "testapp",
            "owner/repo",
            &version,
            PUB_SEED,
            b"payload".to_vec(),
        );
        let json = release_json(&release.tag, &html_url, false, false, "n", &[]);
        host_release(&fixture.server, &release, json, None);
        let outcome = check_latest(
            &fixture.config(PUB_SEED, Version::new(1, 0, 0)),
            &mut State::default(),
            false,
        )
        .expect("check");
        assert!(
            matches!(outcome, CheckOutcome::UpToDate { .. }),
            "{version}: {outcome:?}"
        );
    }
}

#[test]
fn prerelease_is_rejected() {
    for (name, tag, flag) in [
        ("semver prerelease", "v1.2.0-beta.1", false),
        ("release flag", "v1.2.0", true),
    ] {
        let fixture = Fixture::new("prerelease");
        let html_url = format!("https://github.com/owner/repo/releases/tag/{tag}");
        let json = release_json(tag, &html_url, flag, false, "n", &[]);
        fixture
            .server
            .set("/repos/owner/repo/releases/latest", Reply::ok(json));
        let error = check_latest(
            &fixture.config(PUB_SEED, Version::new(1, 0, 0)),
            &mut State::default(),
            false,
        )
        .expect_err(name);
        assert_eq!(error.kind(), crate::ErrorKind::Protocol, "{name}");
    }
}

#[test]
fn missing_manifest_asset_is_rejected() {
    let fixture = Fixture::new("nomanifest");
    let json = release_json(
        "v1.2.0",
        "https://github.com/owner/repo/releases/tag/v1.2.0",
        false,
        false,
        "n",
        &[("some-asset.exe".to_owned(), 10)],
    );
    fixture
        .server
        .set("/repos/owner/repo/releases/latest", Reply::ok(json));
    let error = check_latest(
        &fixture.config(PUB_SEED, Version::new(1, 0, 0)),
        &mut State::default(),
        false,
    )
    .expect_err("no manifest");
    assert_eq!(error.kind(), crate::ErrorKind::Protocol);
}

#[test]
fn oversized_manifest_body_is_rejected() {
    let fixture = Fixture::new("bigmanifest");
    let (release, mut json) = standard_release(b"payload");
    // Advertise a small manifest size so the release-level check passes.
    let mut json_value: serde_json::Value = serde_json::from_slice(&json).expect("json");
    for asset in json_value["assets"].as_array_mut().expect("assets") {
        if asset["name"] == MANIFEST_ASSET {
            asset["size"] = 10.into();
        }
    }
    json = serde_json::to_vec(&json_value).expect("json");
    host_release(&fixture.server, &release, json, None);
    fixture.server.set(
        &format!("/{}/{}", release.tag, MANIFEST_ASSET),
        Reply::ok(vec![b'{'; MAX_MANIFEST_BYTES as usize + 1]),
    );
    let error = check_latest(
        &fixture.config(PUB_SEED, Version::new(1, 0, 0)),
        &mut State::default(),
        false,
    )
    .expect_err("oversized manifest");
    assert_eq!(error.kind(), crate::ErrorKind::Oversize);
}

#[test]
fn oversized_release_json_is_rejected() {
    let fixture = Fixture::new("bigjson");
    fixture.server.set(
        "/repos/owner/repo/releases/latest",
        Reply::ok(vec![b' '; MAX_RELEASE_JSON as usize + 1]),
    );
    let error = check_latest(
        &fixture.config(PUB_SEED, Version::new(1, 0, 0)),
        &mut State::default(),
        false,
    )
    .expect_err("oversized json");
    assert_eq!(error.kind(), crate::ErrorKind::Oversize);
}

// ---------------------------------------------------------------------------
// Download tests
// ---------------------------------------------------------------------------

fn available(fixture: &Fixture, package: &[u8]) -> (UpdaterConfig, ReleaseInfo) {
    let (release, json) = standard_release(package);
    host_release(&fixture.server, &release, json, None);
    let cfg = fixture.config(PUB_SEED, Version::new(1, 0, 0));
    let mut state = State::default();
    let CheckOutcome::Available(info) = check_latest(&cfg, &mut state, false).expect("check")
    else {
        panic!("expected Available");
    };
    (cfg, info)
}

#[test]
fn truncated_download_is_rejected_and_cleaned_up() {
    let fixture = Fixture::new("truncated");
    let (cfg, info) = available(&fixture, b"0123456789abcdef");
    fixture.server.set(
        &format!("/{}/{}", info.tag, info.asset_name),
        Reply::ok(b"0123456789".to_vec()).truncated(),
    );
    let error = download_verified(&cfg, &info, |_, _| {}, &AtomicBool::new(false))
        .expect_err("truncated download");
    assert!(
        matches!(error.kind(), crate::ErrorKind::Io | crate::ErrorKind::Hash),
        "{error}"
    );
    assert!(!cfg.downloads_dir().join(&info.asset_name).exists());
    assert!(
        !cfg.downloads_dir()
            .join(format!("{}.partial", info.asset_name))
            .exists()
    );
}

#[test]
fn hash_mismatch_is_rejected_and_cleaned_up() {
    let fixture = Fixture::new("hashmismatch");
    let (cfg, info) = available(&fixture, b"0123456789abcdef");
    let mut tampered = b"0123456789abcdef".to_vec();
    tampered[0] = b'X';
    fixture.server.set(
        &format!("/{}/{}", info.tag, info.asset_name),
        Reply::ok(tampered),
    );
    let error = download_verified(&cfg, &info, |_, _| {}, &AtomicBool::new(false))
        .expect_err("hash mismatch");
    assert_eq!(error.kind(), crate::ErrorKind::Hash);
    assert!(!cfg.downloads_dir().join(&info.asset_name).exists());
    assert!(
        !cfg.downloads_dir()
            .join(format!("{}.partial", info.asset_name))
            .exists()
    );
}

#[test]
fn redirect_to_disallowed_host_is_rejected() {
    let fixture = Fixture::new("redirect");
    let (cfg, info) = available(&fixture, b"payload");
    fixture.server.set(
        &format!("/{}/{}", info.tag, info.asset_name),
        Reply::ok(Vec::new()).redirect_to("https://evil.example/package.exe"),
    );
    let error = download_verified(&cfg, &info, |_, _| {}, &AtomicBool::new(false))
        .expect_err("redirect rejected");
    assert_eq!(error.kind(), crate::ErrorKind::Network);
    assert!(!cfg.downloads_dir().join(&info.asset_name).exists());
}

// ---------------------------------------------------------------------------
// Backoff and rate limiting
// ---------------------------------------------------------------------------

#[test]
fn failure_backoff_is_persisted_and_defers_the_next_check() {
    let fixture = Fixture::new("backoff");
    fixture
        .server
        .set("/repos/owner/repo/releases/latest", Reply::status(500));
    let cfg = fixture.config(PUB_SEED, Version::new(1, 0, 0));
    let mut state = State::default();

    let error = check_latest(&cfg, &mut state, false).expect_err("500");
    assert_eq!(error.kind(), crate::ErrorKind::Http);
    assert_eq!(state.consecutive_failures, 1);
    let retry_at = state.retry_at_epoch().expect("retry time");
    let now = crate::timeutil::now_epoch();
    assert!(retry_at >= now + 3600 - 5, "retry {retry_at} now {now}");

    let reloaded = State::load(&cfg.state_dir);
    assert_eq!(reloaded.retry_at_epoch(), Some(retry_at));

    let hits_before = fixture.server.hits();
    let outcome = check_latest(&cfg, &mut state, false).expect("deferred");
    assert!(
        matches!(outcome, CheckOutcome::Deferred { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        fixture.server.hits(),
        hits_before,
        "deferred must not hit network"
    );

    let _ = check_latest(&cfg, &mut state, true).expect_err("forced retry still fails");
    assert_eq!(state.consecutive_failures, 2);
}

#[test]
fn rate_limit_retry_after_is_honoured_even_for_manual_checks() {
    let fixture = Fixture::new("ratelimit");
    fixture.server.set(
        "/repos/owner/repo/releases/latest",
        Reply::status(403).header("Retry-After", "120"),
    );
    let cfg = fixture.config(PUB_SEED, Version::new(1, 0, 0));
    let mut state = State::default();

    let outcome = check_latest(&cfg, &mut state, false).expect("rate limited");
    let CheckOutcome::Deferred { .. } = outcome else {
        panic!("expected Deferred, got {outcome:?}");
    };
    assert!(state.retry_is_ratelimit);
    let now = crate::timeutil::now_epoch();
    let retry_at = state.retry_at_epoch().expect("retry time");
    assert!((now + 110..=now + 130).contains(&retry_at));

    let hits_before = fixture.server.hits();
    let outcome = check_latest(&cfg, &mut state, true).expect("still deferred");
    assert!(matches!(outcome, CheckOutcome::Deferred { .. }));
    assert_eq!(fixture.server.hits(), hits_before);
}

#[test]
fn rate_limit_reset_header_is_honoured() {
    let fixture = Fixture::new("reset");
    let now = crate::timeutil::now_epoch();
    fixture.server.set(
        "/repos/owner/repo/releases/latest",
        Reply::status(429)
            .header("x-ratelimit-remaining", "0")
            .header("x-ratelimit-reset", &(now + 60).to_string()),
    );
    let cfg = fixture.config(PUB_SEED, Version::new(1, 0, 0));
    let mut state = State::default();
    let outcome = check_latest(&cfg, &mut state, false).expect("rate limited");
    assert!(matches!(outcome, CheckOutcome::Deferred { .. }));
    assert!(state.retry_is_ratelimit);
    let retry_at = state.retry_at_epoch().expect("retry");
    assert!((now + 50..=now + 70).contains(&retry_at));
}

// ---------------------------------------------------------------------------
// Installer handoff
// ---------------------------------------------------------------------------

#[test]
fn launch_installer_refuses_a_live_lock() {
    let fixture = Fixture::new("installlock");
    let cfg = fixture.config(PUB_SEED, Version::new(1, 0, 0));
    let package = b"installer payload".to_vec();
    fs::create_dir_all(cfg.downloads_dir()).expect("downloads dir");
    let path = cfg.downloads_dir().join(asset_name(&Version::new(1, 2, 0)));
    fs::write(&path, &package).expect("package");
    let info = ReleaseInfo {
        version: Version::new(1, 2, 0),
        tag: "v1.2.0".to_owned(),
        notes: String::new(),
        html_url: "https://github.com/owner/repo/releases/tag/v1.2.0".to_owned(),
        published: String::new(),
        asset_name: path
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned(),
        size: package.len() as u64,
        sha256: crate::verify::sha256_hex(&package),
    };
    fs::create_dir_all(&cfg.state_dir).expect("state dir");
    fs::write(cfg.install_lock_file(), format!("{}\n", std::process::id())).expect("lock");
    let error = launch_installer(&cfg, &path, &info, &[], 1).expect_err("live lock");
    assert_eq!(error.kind(), crate::ErrorKind::Locked);
}

// ---------------------------------------------------------------------------
// Controller
// ---------------------------------------------------------------------------

fn wait_for(
    controller: &UpdateController,
    predicate: impl Fn(&UpdateStatus) -> bool,
    timeout: Duration,
) -> UpdateStatus {
    let deadline = Instant::now() + timeout;
    loop {
        let status = controller.status();
        if predicate(&status) {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for status; last was {status:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn controller_stages_verified_update() {
    let fixture = Fixture::new("controller");
    let payload = b"controller payload".to_vec();
    let (release, json) = standard_release(&payload);
    host_release(&fixture.server, &release, json, Some("\"ctrl\""));
    let cfg = fixture.config(PUB_SEED, Version::new(1, 0, 0));

    let schedule = Schedule {
        initial_delay: Duration::from_millis(20),
        min_interval_since_last_check: Duration::from_secs(3600),
        periodic_interval: Duration::from_secs(3600),
    };
    let mut controller = UpdateController::start(
        cfg,
        Preferences {
            auto_check: true,
            auto_download: true,
            install_mode: InstallMode::Automatic,
        },
        schedule,
        None,
    )
    .expect("start controller");

    let status = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let status = controller.status();
            if matches!(status, UpdateStatus::Ready(..)) {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "timed out; last was {status:?}, server hits {}",
                fixture.server.hits()
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    let UpdateStatus::Ready(info, path) = status else {
        unreachable!();
    };
    assert_eq!(info.version, Version::new(1, 2, 0));
    assert_eq!(fs::read(&path).expect("staged package"), payload);

    controller.set_preferences(Preferences {
        auto_check: false,
        ..Preferences::default()
    });
    assert!(matches!(controller.status(), UpdateStatus::Disabled));
    controller.shutdown();
}

#[test]
fn controller_check_now_bypasses_the_schedule() {
    let fixture = Fixture::new("checknow");
    let (release, json) = standard_release(b"payload");
    host_release(&fixture.server, &release, json, Some("\"now\""));
    let cfg = fixture.config(PUB_SEED, Version::new(1, 0, 0));

    let schedule = Schedule {
        initial_delay: Duration::from_secs(3600),
        min_interval_since_last_check: Duration::from_secs(3600),
        periodic_interval: Duration::from_secs(3600),
    };
    let mut controller =
        UpdateController::start(cfg, Preferences::default(), schedule, None).expect("start");
    assert!(matches!(controller.status(), UpdateStatus::Idle));
    controller.check_now();
    let status = wait_for(
        &controller,
        |status| matches!(status, UpdateStatus::Available(_) | UpdateStatus::Ready(..)),
        Duration::from_secs(10),
    );
    assert!(matches!(
        status,
        UpdateStatus::Available(_) | UpdateStatus::Ready(..)
    ));
    controller.shutdown();
}

#[test]
fn controller_with_auto_check_disabled_never_touches_the_network() {
    let fixture = Fixture::new("disabled");
    let cfg = fixture.config(PUB_SEED, Version::new(1, 0, 0));
    let schedule = Schedule {
        initial_delay: Duration::from_millis(10),
        min_interval_since_last_check: Duration::ZERO,
        periodic_interval: Duration::from_secs(3600),
    };
    let mut controller = UpdateController::start(
        cfg,
        Preferences {
            auto_check: false,
            ..Preferences::default()
        },
        schedule,
        None,
    )
    .expect("start");
    assert!(matches!(controller.status(), UpdateStatus::Disabled));
    thread::sleep(Duration::from_millis(200));
    assert_eq!(fixture.server.hits(), 0);
    assert!(matches!(controller.status(), UpdateStatus::Disabled));
    controller.shutdown();
}
