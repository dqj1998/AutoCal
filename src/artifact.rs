use crate::config::Result;
use rustix::fs::{Mode, OFlags, open, openat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Cursor, Read, Write};
use std::path::Path;

const DOCUMENT_MAX: usize = 50_000_000;
const PHOTO_MAX: usize = 10_000_000;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Image {
    pub file: String,
    pub sha256: String,
    pub size: usize,
    pub width: u32,
    pub height: u32,
    pub document: bool,
}

fn name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && !value.starts_with('.')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn read_at(directory: &Path, file: &str, limit: usize) -> Result<Vec<u8>> {
    if !name(file) {
        return Err("artifact_filename_invalid".into());
    }
    let mut dir = open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|_| "artifact_directory_invalid")?;
    if !directory.is_absolute() {
        return Err("artifact_absolute_directory_required".into());
    }
    // The run directory is chosen by AutoCal, but its prefix can legitimately be
    // a symlink (macOS `/var` -> `/private/var`). Resolve that prefix once, then
    // still walk every component without following links.
    let directory = directory
        .canonicalize()
        .map_err(|_| "artifact_directory_invalid")?;
    for component in directory.components() {
        match component {
            std::path::Component::RootDir => {}
            std::path::Component::Normal(name) => {
                dir = openat(
                    &dir,
                    name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .map_err(|_| "artifact_parent_link_or_path_invalid")?;
            }
            _ => return Err("artifact_parent_component_invalid".into()),
        }
    }
    let fd = openat(
        &dir,
        file,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| "artifact_open_failed_no_links")?;
    let file = std::fs::File::from(fd);
    let metadata = file.metadata().map_err(|_| "artifact_metadata_failed")?;
    if !metadata.is_file() || metadata.len() > limit as u64 {
        return Err("artifact_not_regular_or_oversized".into());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "artifact_read_failed")?;
    if bytes.len() > limit {
        return Err("artifact_grew_beyond_limit".into());
    }
    Ok(bytes)
}

fn sanitize(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_limits(png::Limits {
        bytes: 128 * 1024 * 1024,
    });
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|_| "artifact_invalid_png")?;
    if reader.info().animation_control.is_some() {
        return Err("animated_artifact_unsupported".into());
    }
    let length = reader
        .output_buffer_size()
        .filter(|n| *n <= 128 * 1024 * 1024)
        .ok_or("artifact_decoded_limit")?;
    let mut pixels = vec![0; length];
    let info = reader
        .next_frame(&mut pixels)
        .map_err(|_| "artifact_invalid_png_data")?;
    reader.finish().map_err(|_| "artifact_invalid_png_end")?;
    let mut clean = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut clean, info.width, info.height);
        encoder.set_color(info.color_type);
        encoder.set_depth(info.bit_depth);
        let mut writer = encoder
            .write_header()
            .map_err(|_| "artifact_reencode_failed")?;
        writer
            .write_image_data(&pixels[..info.buffer_size()])
            .map_err(|_| "artifact_reencode_failed")?;
    }
    Ok(clean)
}

fn validate(file: String, bytes: &[u8]) -> Result<Image> {
    if bytes.len() > DOCUMENT_MAX {
        return Err("artifact_document_limit".into());
    }
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_limits(png::Limits {
        bytes: 128 * 1024 * 1024,
    });
    let mut reader = decoder.read_info().map_err(|_| "artifact_invalid_png")?;
    if reader.info().animation_control.is_some() {
        return Err("animated_artifact_unsupported".into());
    }
    let length = reader
        .output_buffer_size()
        .filter(|n| *n <= 128 * 1024 * 1024)
        .ok_or("artifact_decoded_limit")?;
    let mut pixels = vec![0; length];
    let info = reader
        .next_frame(&mut pixels)
        .map_err(|_| "artifact_invalid_png_data")?;
    reader.finish().map_err(|_| "artifact_invalid_png_end")?;
    let (width, height) = (info.width, info.height);
    if width == 0 || height == 0 {
        return Err("artifact_empty_image".into());
    }
    Ok(Image {
        file,
        sha256: format!("{:x}", Sha256::digest(bytes)),
        size: bytes.len(),
        width,
        height,
        document: bytes.len() > PHOTO_MAX
            || u64::from(width) + u64::from(height) > 10_000
            || u64::from(width.max(height)) > 20 * u64::from(width.min(height)),
    })
}

pub(crate) fn freeze(run_directory: &Path) -> Result<Vec<Image>> {
    let incoming = run_directory.join("incoming");
    let frozen = run_directory.join("frozen");
    crate::supervisor::private_directory(&frozen)
        .map_err(|_| "artifact_freeze_directory_failed")?;
    let manifest = match read_at(&incoming, "artifacts.json", 65_536) {
        Ok(bytes) => serde_json::from_slice::<Vec<String>>(&bytes)
            .map_err(|_| "artifact_manifest_invalid")?,
        Err(_)
            if std::fs::symlink_metadata(incoming.join("artifacts.json"))
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(vec![]);
        }
        Err(error) => return Err(error),
    };
    if manifest.len() > 100 {
        return Err("artifact_count_limit".into());
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut images = Vec::new();
    for (index, source) in manifest.iter().enumerate() {
        if !seen.insert(source) || !source.ends_with(".png") {
            return Err("artifact_manifest_duplicate_or_type".into());
        }
        let bytes = sanitize(&read_at(&incoming, source, DOCUMENT_MAX)?)?;
        let file = format!("{index:03}.png");
        let image = validate(file.clone(), &bytes)?;
        let mut output =
            tempfile::NamedTempFile::new_in(&frozen).map_err(|_| "artifact_freeze_failed")?;
        output
            .write_all(&bytes)
            .and_then(|_| output.as_file().sync_all())
            .map_err(|_| "artifact_freeze_failed")?;
        output
            .persist_noclobber(frozen.join(file))
            .map_err(|_| "artifact_already_frozen_no_overwrite")?;
        images.push(image);
    }
    std::fs::File::open(&frozen)
        .and_then(|file| file.sync_all())
        .map_err(|_| "artifact_sync_failed")?;
    Ok(images)
}

pub(crate) fn upload_bytes(directory: &Path, image: &Image) -> Result<Vec<u8>> {
    let bytes = read_at(&directory.join("frozen"), &image.file, DOCUMENT_MAX)?;
    let checked = validate(image.file.clone(), &bytes)?;
    if checked.sha256 != image.sha256
        || checked.size != image.size
        || checked.document != image.document
        || checked.width != image.width
        || checked.height != image.height
    {
        return Err("frozen_artifact_changed".into());
    }
    // Transport receives these very bytes, never reopens a path after validation.
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn freeze_rejects_links_and_changed_content() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("incoming");
        std::fs::create_dir(&input).unwrap();
        std::fs::write(input.join("artifacts.json"), "[\"screen.png\"]").unwrap();
        std::os::unix::fs::symlink("/etc/hosts", input.join("screen.png")).unwrap();
        assert!(freeze(root.path()).is_err());
        std::fs::remove_file(input.join("screen.png")).unwrap();
        let mut bytes = vec![];
        {
            let mut writer = png::Encoder::new(&mut bytes, 2, 1).write_header().unwrap();
            writer.write_image_data(&[0, 0]).unwrap();
        }
        std::fs::write(input.join("screen.png"), &bytes).unwrap();
        let images = freeze(root.path()).unwrap();
        assert_eq!(
            upload_bytes(root.path(), &images[0]).unwrap(),
            sanitize(&bytes).unwrap()
        );
        std::fs::write(root.path().join("frozen/000.png"), b"not an image").unwrap();
        assert!(upload_bytes(root.path(), &images[0]).is_err());
    }
    #[test]
    fn invalid_image_never_becomes_document() {
        assert!(validate("x.png".into(), b"\x89PNG\r\n\x1a\n").is_err());
        let mut bytes = vec![];
        {
            let mut writer = png::Encoder::new(&mut bytes, 100, 1)
                .write_header()
                .unwrap();
            writer.write_image_data(&[0; 100]).unwrap();
        }
        assert!(validate("x.png".into(), &bytes).unwrap().document);
    }
}
