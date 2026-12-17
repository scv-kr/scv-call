use super::*;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const TARGET: &str = "x86_64-unknown-linux-gnu";

fn temp_dir(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "scv-call-update-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A release archive whose `scv-call` is a script printing `version_line`.
fn archive(dir: &Path, stem: &str, version_line: &str) -> Vec<u8> {
    let root = dir.join("build");
    let bin = root.join(stem).join("scv-call");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    fs::write(&bin, format!("#!/bin/sh\necho '{version_line}'\n")).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let out = dir.join("archive.tar.gz");
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&out)
        .arg("-C")
        .arg(&root)
        .arg(stem)
        .status()
        .unwrap();
    assert!(status.success());
    fs::read(out).unwrap()
}

/// Serves a fake release on a loopback port and counts requests.
struct Server {
    base: String,
    hits: Arc<AtomicUsize>,
}

fn release_server(tag: &str, archive: &[u8], digest: Option<&str>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let digest = digest
        .map(str::to_string)
        .unwrap_or_else(|| format!("{:x}", Sha256::digest(archive)));
    let name = format!("scv-call-{tag}-{TARGET}.tar.gz");
    let release = json!({
        "tag_name": tag,
        "assets": [
            {"name": name, "browser_download_url": format!("{base}/dl/{name}")},
            {"name": format!("{name}.sha256"), "browser_download_url": format!("{base}/dl/{name}.sha256")},
        ],
    });
    let routes: Vec<(String, Vec<u8>)> = vec![
        ("/latest".into(), serde_json::to_vec(&release).unwrap()),
        (format!("/dl/{name}"), archive.to_vec()),
        (
            format!("/dl/{name}.sha256"),
            format!("{digest}  {name}\n").into_bytes(),
        ),
    ];
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            counter.fetch_add(1, Ordering::SeqCst);
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let line = String::from_utf8_lossy(&request);
            let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
            let (status, body) = match routes.iter().find(|(route, _)| *route == path) {
                Some((_, body)) => ("200 OK", body.clone()),
                None => ("404 Not Found", Vec::new()),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    Server { base, hits }
}

fn installed_exe(dir: &Path) -> PathBuf {
    let exe = dir.join("scv-call");
    fs::write(&exe, "#!/bin/sh\necho 'scv-call 0.1.0'\n").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o750)).unwrap();
    exe
}

#[test]
fn versions_parse_only_plain_release_numbers() {
    assert_eq!(parse_version("0.1.0"), Some((0, 1, 0)));
    assert_eq!(parse_version("v1.12.3"), Some((1, 12, 3)));
    assert!(parse_version("v0.2.0") > parse_version("0.1.9"));
    for bad in [
        "",
        "1.2",
        "1.2.3.4",
        "1.2.3-rc1",
        "v",
        "1..2",
        "a.b.c",
        "+1.2.3",
    ] {
        assert_eq!(parse_version(bad), None, "{bad}");
    }
}

#[test]
fn checksum_lines_must_name_the_archive() {
    let digest = "ab".repeat(32);
    assert_eq!(
        parse_checksum(&format!("{digest}  x.tar.gz\n"), "x.tar.gz"),
        Some(digest.clone())
    );
    assert_eq!(
        parse_checksum(&format!("{digest} *x.tar.gz"), "x.tar.gz"),
        Some(digest.clone())
    );
    assert_eq!(
        parse_checksum(&format!("{digest}  y.tar.gz"), "x.tar.gz"),
        None
    );
    assert_eq!(parse_checksum("abc  x.tar.gz", "x.tar.gz"), None);
    assert_eq!(
        parse_checksum(&format!("{}  x.tar.gz", "zz".repeat(32)), "x.tar.gz"),
        None
    );
}

#[tokio::test]
async fn a_newer_verified_release_replaces_the_binary() {
    let dir = temp_dir("newer");
    let tag = "v0.2.0";
    let bytes = archive(
        &dir,
        &format!("scv-call-{tag}-{TARGET}"),
        "scv-call 0.2.0 (abc)",
    );
    let server = release_server(tag, &bytes, None);
    let exe = installed_exe(&dir);

    let outcome = update(
        &format!("{}/latest", server.base),
        &exe,
        "0.1.0",
        TARGET,
        false,
    )
    .await
    .unwrap();

    assert!(outcome.update_available && outcome.updated, "{outcome:?}");
    assert_eq!(outcome.latest, "0.2.0");
    let out = Command::new(&exe).arg("--version").output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "scv-call 0.2.0 (abc)"
    );
    let leftovers: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".scv-call-update-")
        })
        .collect();
    assert!(leftovers.is_empty(), "scratch directory left behind");
}

#[tokio::test]
async fn a_checksum_mismatch_leaves_the_binary_untouched() {
    let dir = temp_dir("mismatch");
    let tag = "v0.2.0";
    let bytes = archive(&dir, &format!("scv-call-{tag}-{TARGET}"), "scv-call 0.2.0");
    let server = release_server(tag, &bytes, Some(&"00".repeat(32)));
    let exe = installed_exe(&dir);
    let before = fs::read(&exe).unwrap();

    let err = update(
        &format!("{}/latest", server.base),
        &exe,
        "0.1.0",
        TARGET,
        false,
    )
    .await
    .unwrap_err();

    assert!(format!("{err:#}").contains("SHA-256 mismatch"), "{err:#}");
    assert_eq!(fs::read(&exe).unwrap(), before);
}

#[tokio::test]
async fn a_binary_reporting_another_version_is_not_installed() {
    let dir = temp_dir("wrongversion");
    let tag = "v0.2.0";
    let bytes = archive(&dir, &format!("scv-call-{tag}-{TARGET}"), "scv-call 0.1.5");
    let server = release_server(tag, &bytes, None);
    let exe = installed_exe(&dir);
    let before = fs::read(&exe).unwrap();

    let err = update(
        &format!("{}/latest", server.base),
        &exe,
        "0.1.0",
        TARGET,
        false,
    )
    .await
    .unwrap_err();

    assert!(
        format!("{err:#}").contains("expected scv-call 0.2.0"),
        "{err:#}"
    );
    assert_eq!(fs::read(&exe).unwrap(), before);
}

#[tokio::test]
async fn check_only_and_up_to_date_download_nothing() {
    let dir = temp_dir("check");
    let tag = "v0.2.0";
    let bytes = archive(&dir, &format!("scv-call-{tag}-{TARGET}"), "scv-call 0.2.0");
    let server = release_server(tag, &bytes, None);
    let exe = installed_exe(&dir);
    let before = fs::read(&exe).unwrap();
    let api = format!("{}/latest", server.base);

    let checked = update(&api, &exe, "0.1.0", TARGET, true).await.unwrap();
    assert!(checked.update_available && !checked.updated);
    let current = update(&api, &exe, "0.2.0", TARGET, false).await.unwrap();
    assert!(!current.update_available && !current.updated);
    let newer = update(&api, &exe, "0.3.0", TARGET, false).await.unwrap();
    assert!(!newer.update_available && !newer.updated);

    assert_eq!(
        server.hits.load(Ordering::SeqCst),
        3,
        "only the metadata is fetched"
    );
    assert_eq!(fs::read(&exe).unwrap(), before);
}
