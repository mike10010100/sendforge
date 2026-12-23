//! Unit and integration tests for server range requests, MIME types, and path security.

use std::path::Path;

use sendforge::server::mime::determine_mime_type;
use sendforge::server::range::{parse_range_header, resolve_byte_range, ByteRange};
use sendforge::server::{percent_decode, sanitize_path};

#[test]
fn test_range_header_parsing() {
    assert_eq!(
        parse_range_header("bytes=0-1023"),
        Some(ByteRange::FromTo(0, 1023))
    );
    assert_eq!(
        parse_range_header("bytes=5000-"),
        Some(ByteRange::From(5000))
    );
    assert_eq!(
        parse_range_header("bytes=-500"),
        Some(ByteRange::Suffix(500))
    );
    assert_eq!(parse_range_header("bytes=500-100"), None);
    assert_eq!(parse_range_header("invalid"), None);
}

#[test]
fn test_byte_range_resolution() {
    let total = 10_000;

    // 1. FromTo
    let (s, e, len) = resolve_byte_range(ByteRange::FromTo(0, 1023), total).unwrap();
    assert_eq!((s, e, len), (0, 1023, 1024));

    // 2. FromTo clamped to total_size - 1
    let (s, e, len) = resolve_byte_range(ByteRange::FromTo(9000, 15000), total).unwrap();
    assert_eq!((s, e, len), (9000, 9999, 1000));

    // 3. Single byte 0-0
    let (s, e, len) = resolve_byte_range(ByteRange::FromTo(0, 0), total).unwrap();
    assert_eq!((s, e, len), (0, 0, 1));

    // 4. Open-ended From
    let (s, e, len) = resolve_byte_range(ByteRange::From(5000), total).unwrap();
    assert_eq!((s, e, len), (5000, 9999, 5000));

    // 5. Suffix
    let (s, e, len) = resolve_byte_range(ByteRange::Suffix(500), total).unwrap();
    assert_eq!((s, e, len), (9500, 9999, 500));

    // 6. Unsatisfiable: start >= total
    assert_eq!(resolve_byte_range(ByteRange::From(10_000), total), None);
    assert_eq!(
        resolve_byte_range(ByteRange::FromTo(10_000, 11_000), total),
        None
    );

    // 7. Empty file (0 bytes)
    assert_eq!(resolve_byte_range(ByteRange::FromTo(0, 0), 0), None);
}

#[test]
fn test_mime_type_dispatch() {
    assert_eq!(
        determine_mime_type("/repo.git/info/refs", Path::new("info/refs")),
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        determine_mime_type("/repo.git/HEAD", Path::new("HEAD")),
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        determine_mime_type(
            "/repo.git/objects/info/packs",
            Path::new("objects/info/packs")
        ),
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        determine_mime_type(
            "/objects/12/34567890123456789012345678901234567890",
            Path::new("34567890123456789012345678901234567890")
        ),
        "application/x-git-loose-object"
    );
    assert_eq!(
        determine_mime_type("/objects/pack/pack-123.pack", Path::new("pack-123.pack")),
        "application/x-git-packed-objects"
    );
    assert_eq!(
        determine_mime_type("/objects/pack/pack-123.idx", Path::new("pack-123.idx")),
        "application/x-git-packed-objects-toc"
    );
    assert_eq!(
        determine_mime_type("/index.html", Path::new("index.html")),
        "text/html; charset=utf-8"
    );
    assert_eq!(
        determine_mime_type("/style.css", Path::new("style.css")),
        "text/css; charset=utf-8"
    );
    assert_eq!(
        determine_mime_type("/app.js", Path::new("app.js")),
        "application/javascript; charset=utf-8"
    );
    assert_eq!(
        determine_mime_type("/meta.json", Path::new("meta.json")),
        "application/json; charset=utf-8"
    );
    assert_eq!(
        determine_mime_type("/engine.wasm", Path::new("engine.wasm")),
        "application/wasm"
    );
}

#[test]
fn test_percent_decoding_and_path_traversal() {
    assert_eq!(percent_decode("hello%20world"), "hello world");
    assert_eq!(percent_decode("%2e%2e%2f"), "../");

    let root = Path::new("/srv/git");

    let safe = sanitize_path(root, "/my-repo.git/info/refs").unwrap();
    assert_eq!(safe, root.join("my-repo.git/info/refs"));

    let traversal = sanitize_path(root, "/../etc/passwd");
    assert!(traversal.is_err());

    let encoded_traversal = sanitize_path(root, "/%2e%2e/etc/passwd");
    assert!(encoded_traversal.is_err());
}

#[test]
fn test_symlink_containment_validation() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("server_root");
    std::fs::create_dir_all(&root)?;

    // Safe regular file
    let safe_file = root.join("index.html");
    std::fs::write(&safe_file, b"<h1>Sendforge</h1>")?;

    // Safe symlink pointing inside root
    let safe_link = root.join("link_safe.html");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&safe_file, &safe_link)?;

    // Outside file
    let outside_dir = dir.path().join("outside");
    std::fs::create_dir_all(&outside_dir)?;
    let secret_file = outside_dir.join("secret.txt");
    std::fs::write(&secret_file, b"classified_data")?;

    // Malicious symlink pointing outside root
    let evil_link = root.join("evil_link.txt");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret_file, &evil_link)?;

    // 1. Safe file resolves
    let res = sendforge::server::resolve_candidate_file(&root, "/index.html", false)?;
    assert!(res.is_some());

    // 2. Safe symlink resolves
    #[cfg(unix)]
    {
        let res = sendforge::server::resolve_candidate_file(&root, "/link_safe.html", false)?;
        assert!(res.is_some());
    }

    // 3. Symlink outside root fails with PathTraversal
    #[cfg(unix)]
    {
        let res = sendforge::server::resolve_candidate_file(&root, "/evil_link.txt", false);
        assert!(
            matches!(res, Err(sendforge::error::SendforgeError::PathTraversal(_))),
            "Symlink traversal outside root must be rejected with PathTraversal"
        );
    }

    Ok(())
}

#[test]
fn test_etag_includes_mtime_and_serve_cli_supports_frontend_dist(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let file_path = dir.path().join("HEAD");
    std::fs::write(&file_path, b"ref: refs/heads/aaaa\n")?;
    let meta1 = std::fs::metadata(&file_path)?;
    let etag1 = sendforge::server::compute_file_etag(&meta1);
    assert!(
        etag1.matches('-').count() == 2,
        "ETag must include length and mtime components: {etag1}"
    );

    // Wait briefly so filesystem mtime advances even on coarse-grained filesystems
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&file_path, b"ref: refs/heads/bbbb\n")?;
    let meta2 = std::fs::metadata(&file_path)?;
    assert_eq!(meta1.len(), meta2.len());
    let etag2 = sendforge::server::compute_file_etag(&meta2);
    assert_ne!(
        etag1, etag2,
        "Equal-length updated file must produce a distinct ETag"
    );

    // Verify `sendforge serve --help` advertises `--frontend-dist`
    let bin_path = env!("CARGO_BIN_EXE_sendforge");
    let output = std::process::Command::new(bin_path)
        .args(["serve", "--help"])
        .output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("--frontend-dist"),
        "serve --help must expose --frontend-dist flag"
    );

    Ok(())
}
