//! Local image path validation and bounded reading for Gemini web attachments.
//!
//! Every image path is validated before EGO is ever started: absolute regular files only
//! (no symlinks, directories, or device files), fixed image extensions, bounded count
//! ([`MAX_IMAGES`]) and bounded byte size ([`MAX_IMAGE_BYTES`]). Error messages stay in
//! concise Korean and never leak system paths or sensitive details.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use super::error::GeminiError;

/// Maximum number of images attached to a single Gemini web turn.
pub const MAX_IMAGES: usize = 10;
/// Maximum size in bytes of each attached image (20 MiB).
pub const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum character length kept for a sanitized attachment filename.
const MAX_FILENAME_CHARS: usize = 120;

/// One local image file that passed path, file-type, extension and size checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedImage {
    pub file_name: String,
    pub mime_type: &'static str,
    pub bytes: Vec<u8>,
}

/// MIME type for supported image extensions (case-insensitive); unsupported extensions yield `None`.
pub fn mime_for_extension(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?;
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

fn default_filename_for_mime(mime_type: &str) -> &'static str {
    match mime_type {
        "image/jpeg" => "image.jpg",
        "image/webp" => "image.webp",
        "image/gif" => "image.gif",
        _ => "image.png",
    }
}

/// Clean an image file name for multipart headers and turn metadata: strips control characters,
/// path separators and quotes, caps length at 120 characters, and falls back to a default name
/// matching `mime_type` when nothing usable remains.
pub fn sanitize_image_filename(path: &Path, mime_type: &str) -> String {
    let raw = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let filtered: String = raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | '\r' | '\n' | '"' | '\''))
        .collect();
    let trimmed = filtered.trim();
    let truncated = if trimmed.chars().count() <= MAX_FILENAME_CHARS {
        trimmed.to_string()
    } else if let Some((stem, ext)) = trimmed.rsplit_once('.') {
        if !stem.trim().is_empty()
            && !ext.is_empty()
            && ext.len() <= 8
            && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            let keep = MAX_FILENAME_CHARS.saturating_sub(ext.len() + 1);
            let stem_cut: String = stem.chars().take(keep).collect();
            format!("{}.{ext}", stem_cut.trim_end())
        } else {
            trimmed.chars().take(MAX_FILENAME_CHARS).collect()
        }
    } else {
        trimmed.chars().take(MAX_FILENAME_CHARS).collect()
    };
    let cleaned = truncated.trim();
    if cleaned.is_empty()
        || cleaned.trim_matches('.').is_empty()
        || (cleaned.starts_with('.') && Path::new(cleaned).extension().is_none())
    {
        default_filename_for_mime(mime_type).to_string()
    } else {
        cleaned.to_string()
    }
}

fn symlink_err() -> GeminiError {
    GeminiError::InvalidRequest(
        "심볼릭 링크는 이미지로 첨부할 수 없습니다(일반 파일만 허용).".into(),
    )
}

fn read_validated_regular_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>, GeminiError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(GeminiError::InvalidRequest(
                "이미지 파일을 찾을 수 없습니다.".into(),
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(GeminiError::InvalidRequest(
                "이미지 파일에 접근할 권한이 없습니다.".into(),
            ));
        }
        Err(_) => {
            return Err(GeminiError::InvalidRequest(
                "이미지 파일 정보를 확인할 수 없습니다.".into(),
            ));
        }
    };
    if meta.file_type().is_symlink() {
        return Err(symlink_err());
    }
    if !meta.file_type().is_file() {
        return Err(GeminiError::InvalidRequest(
            "일반 파일이 아닌 경로(폴더·장치 파일 등)는 이미지로 첨부할 수 없습니다.".into(),
        ));
    }
    if meta.len() == 0 {
        return Err(GeminiError::InvalidRequest(
            "비어 있는 이미지 파일은 첨부할 수 없습니다.".into(),
        ));
    }
    if meta.len() > max_bytes {
        return Err(GeminiError::InvalidRequest(
            "이미지 파일 크기가 제한(20MB)을 초과했습니다.".into(),
        ));
    }

    read_opened_image(path, max_bytes)
}

/// Open `path` and judge it again by what was really opened: it may have been swapped since the
/// check above.
fn read_opened_image(path: &Path, max_bytes: u64) -> Result<Vec<u8>, GeminiError> {
    let file = match teamproxy_platform::open_for_read_nofollow(path) {
        Ok(Some(f)) => f,
        Ok(None) => return Err(symlink_err()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(GeminiError::InvalidRequest(
                "이미지 파일을 찾을 수 없습니다.".into(),
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(GeminiError::InvalidRequest(
                "이미지 파일에 접근할 권한이 없습니다.".into(),
            ));
        }
        Err(_) => {
            return Err(GeminiError::InvalidRequest(
                "이미지 파일을 열 수 없습니다.".into(),
            ));
        }
    };
    let opened_meta = file.metadata().map_err(|_| {
        GeminiError::InvalidRequest("이미지 파일 정보를 확인할 수 없습니다.".into())
    })?;
    if !opened_meta.file_type().is_file() {
        return Err(GeminiError::InvalidRequest(
            "일반 파일이 아닌 경로(폴더·장치 파일 등)는 이미지로 첨부할 수 없습니다.".into(),
        ));
    }
    if opened_meta.len() > max_bytes {
        return Err(GeminiError::InvalidRequest(
            "이미지 파일 크기가 제한(20MB)을 초과했습니다.".into(),
        ));
    }

    let reserve = usize::try_from(opened_meta.len().min(max_bytes)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(reserve);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| GeminiError::InvalidRequest("이미지 파일을 읽지 못했습니다.".into()))?;
    if bytes.is_empty() {
        return Err(GeminiError::InvalidRequest(
            "비어 있는 이미지 파일은 첨부할 수 없습니다.".into(),
        ));
    }
    if bytes.len() as u64 > max_bytes {
        return Err(GeminiError::InvalidRequest(
            "이미지 파일 크기가 제한(20MB)을 초과했습니다.".into(),
        ));
    }
    Ok(bytes)
}

fn validate_and_read_images_with_max_bytes(
    paths: &[PathBuf],
    max_bytes: u64,
) -> Result<Vec<ValidatedImage>, GeminiError> {
    if paths.len() > MAX_IMAGES {
        return Err(GeminiError::InvalidRequest(
            "이미지는 한 번에 최대 10개까지 첨부할 수 있습니다.".into(),
        ));
    }
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let Some(raw) = path.to_str() else {
            return Err(GeminiError::InvalidRequest(
                "이미지 경로에 올바르지 않은 문자가 포함되어 있습니다.".into(),
            ));
        };
        if raw.trim().is_empty() || raw.chars().any(char::is_control) {
            return Err(GeminiError::InvalidRequest(
                "이미지 경로가 비어 있거나 제어 문자가 포함되어 있습니다.".into(),
            ));
        }
        if !path.is_absolute() {
            return Err(GeminiError::InvalidRequest(
                "이미지 경로는 절대 경로여야 합니다.".into(),
            ));
        }
        let Some(mime_type) = mime_for_extension(path) else {
            return Err(GeminiError::InvalidRequest(
                "지원하지 않는 이미지 형식입니다(png, jpg, jpeg, webp, gif만 허용).".into(),
            ));
        };
        let bytes = read_validated_regular_file(path, max_bytes)?;
        let file_name = sanitize_image_filename(path, mime_type);
        out.push(ValidatedImage {
            file_name,
            mime_type,
            bytes,
        });
    }
    Ok(out)
}

/// Validate every path and read all image bytes into memory before sending anything to EGO.
pub fn validate_and_read_images(paths: &[PathBuf]) -> Result<Vec<ValidatedImage>, GeminiError> {
    validate_and_read_images_with_max_bytes(paths, MAX_IMAGE_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_supported_image_extensions_case_insensitively() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            ("a.png", "image/png", b"\x89PNG\r\n\x1a\n".as_slice()),
            ("b.JPG", "image/jpeg", b"\xff\xd8\xff\xe0".as_slice()),
            ("c.JpEg", "image/jpeg", b"\xff\xd8\xff\xe1".as_slice()),
            ("d.webp", "image/webp", b"RIFF1234WEBP".as_slice()),
            ("e.GIF", "image/gif", b"GIF89a".as_slice()),
        ];
        let mut paths = Vec::new();
        for (name, _, data) in &cases {
            let p = dir.path().join(name);
            std::fs::write(&p, data).unwrap();
            paths.push(p);
        }
        let loaded = validate_and_read_images(&paths).unwrap();
        assert_eq!(loaded.len(), cases.len());
        for (img, (name, mime, data)) in loaded.iter().zip(cases.iter()) {
            assert_eq!(img.file_name, *name);
            assert_eq!(img.mime_type, *mime);
            assert_eq!(img.bytes.as_slice(), *data);
        }
        assert!(validate_and_read_images(&[]).unwrap().is_empty());
    }

    #[test]
    fn rejects_more_than_max_images() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("one.png");
        std::fs::write(&img, b"png").unwrap();
        let paths = vec![img; MAX_IMAGES + 1];
        let err = validate_and_read_images(&paths).unwrap_err();
        assert_eq!(err.kind(), "invalid_request");
        assert!(err.to_string().contains("10개"), "{err}");
    }

    #[test]
    fn rejects_empty_control_relative_and_unsupported_paths() {
        let dir = tempfile::tempdir().unwrap();
        for bad in [
            PathBuf::from(""),
            PathBuf::from("   "),
            dir.path().join("bad\nname.png"),
            dir.path().join("bad\0name.png"),
        ] {
            let err = validate_and_read_images(&[bad]).unwrap_err();
            assert_eq!(err.kind(), "invalid_request");
        }

        let err = validate_and_read_images(&[PathBuf::from("relative/photo.png")]).unwrap_err();
        assert_eq!(err.kind(), "invalid_request");
        assert!(err.to_string().contains("절대 경로"), "{err}");

        for name in ["note.txt", "vector.svg", "doc.pdf", "noext"] {
            let p = dir.path().join(name);
            std::fs::write(&p, b"data").unwrap();
            assert_eq!(mime_for_extension(&p), None, "{name}");
            let err = validate_and_read_images(&[p]).unwrap_err();
            assert_eq!(err.kind(), "invalid_request", "{name}");
            assert!(err.to_string().contains("지원하지 않는 이미지 형식"), "{err}");
        }
    }

    #[test]
    fn rejects_symlink_directory_missing_empty_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();

        // Missing file.
        let missing = dir.path().join("missing.png");
        let err = validate_and_read_images(&[missing]).unwrap_err();
        assert_eq!(err.kind(), "invalid_request");
        assert!(err.to_string().contains("찾을 수 없습니다"), "{err}");

        // Directory with image extension.
        let sub = dir.path().join("folder.png");
        std::fs::create_dir_all(&sub).unwrap();
        let err = validate_and_read_images(&[sub]).unwrap_err();
        assert_eq!(err.kind(), "invalid_request");
        assert!(err.to_string().contains("일반 파일이 아닌 경로"), "{err}");

        // Empty (0-byte) file.
        let empty = dir.path().join("empty.png");
        std::fs::write(&empty, b"").unwrap();
        let err = validate_and_read_images(&[empty]).unwrap_err();
        assert_eq!(err.kind(), "invalid_request");
        assert!(err.to_string().contains("비어 있는"), "{err}");

        // Oversized file: both the real 20MB+1 sparse file and the small-limit read path.
        let sparse = dir.path().join("too_big.png");
        std::fs::File::create(&sparse)
            .unwrap()
            .set_len(MAX_IMAGE_BYTES + 1)
            .unwrap();
        let err = validate_and_read_images(&[sparse]).unwrap_err();
        assert_eq!(err.kind(), "invalid_request");
        assert!(err.to_string().contains("20MB"), "{err}");

        let small = dir.path().join("small.png");
        std::fs::write(&small, [1u8; 32]).unwrap();
        assert_eq!(
            validate_and_read_images_with_max_bytes(std::slice::from_ref(&small), 32)
                .unwrap()
                .len(),
            1
        );
        let err = validate_and_read_images_with_max_bytes(&[small], 31).unwrap_err();
        assert_eq!(err.kind(), "invalid_request");
        assert!(err.to_string().contains("20MB"), "{err}");

        // Symlink to a real image (platform-neutral helper; Windows creates a `.cmd` shim instead).
        let target = dir.path().join("real.png");
        std::fs::write(&target, b"real-image-bytes").unwrap();
        let link = teamproxy_platform::create_multicall_link(&target, dir.path(), "linked.png").unwrap();
        if link.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
            let err = validate_and_read_images(&[link]).unwrap_err();
            assert_eq!(err.kind(), "invalid_request");
            assert!(err.to_string().contains("심볼릭 링크"), "{err}");
        }
    }

    #[test]
    fn a_path_swapped_after_the_check_is_refused_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("private.png");
        std::fs::write(&target, b"private-bytes").unwrap();
        let link = teamproxy_platform::create_multicall_link(&target, dir.path(), "swapped.png").unwrap();
        if link.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
            let err = read_opened_image(&link, MAX_IMAGE_BYTES).unwrap_err();
            assert!(err.to_string().contains("심볼릭 링크"), "{err}");
        }

        // A named pipe nobody writes to (Unix): opening it must not wait for a writer.
        let pipe = dir.path().join("pipe.png");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        if made.is_ok_and(|s| s.success()) {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(read_opened_image(&pipe, MAX_IMAGE_BYTES)));
            let err = rx
                .recv_timeout(teamproxy_testkit::HANG_GUARD)
                .expect("opening a named pipe never waits")
                .unwrap_err();
            assert!(err.to_string().contains("일반 파일이 아닌 경로"), "{err}");
        }
        assert_eq!(read_opened_image(&target, MAX_IMAGE_BYTES).unwrap(), b"private-bytes");
    }

    #[test]
    fn rejects_unix_device_file_when_present() {
        let dev_null = Path::new("/dev/null");
        if dev_null.exists() {
            let err = validate_and_read_images(&[dev_null.to_path_buf()]).unwrap_err();
            assert_eq!(err.kind(), "invalid_request");
            let meta_err = read_validated_regular_file(dev_null, MAX_IMAGE_BYTES).unwrap_err();
            assert_eq!(meta_err.kind(), "invalid_request");
            assert!(meta_err.to_string().contains("일반 파일이 아닌 경로"), "{meta_err}");
        }
    }

    #[test]
    fn sanitizes_filenames_for_headers_and_caps_length() {
        assert_eq!(
            sanitize_image_filename(Path::new("/tmp/shot\"1'\r\n\\x.png"), "image/png"),
            "shot1x.png"
        );
        assert_eq!(
            sanitize_image_filename(Path::new("/tmp/\r\n\"'"), "image/jpeg"),
            "image.jpg"
        );
        assert_eq!(
            sanitize_image_filename(Path::new("/tmp/\"\n.png"), "image/png"),
            "image.png"
        );
        assert_eq!(
            sanitize_image_filename(Path::new("/"), "image/webp"),
            "image.webp"
        );
        let long = format!("/tmp/{}.png", "a".repeat(200));
        let cleaned = sanitize_image_filename(Path::new(&long), "image/png");
        assert_eq!(cleaned.chars().count(), MAX_FILENAME_CHARS);
        assert!(cleaned.ends_with(".png"), "{cleaned}");
    }
}
