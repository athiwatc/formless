//! Generated fixtures only. Exercise the real intake and provider projection
//! without a camera, personal files, network requests or a provider account.

use super::*;
use crate::{config::ProviderCfg, daemon::Daemon, provider::Provider, Config, Paths, Store};
use base64::{engine::general_purpose::STANDARD, Engine};
use formless_protocol::Request;
use image::{ImageDecoder, ImageEncoder, ImageFormat};
use serde_json::{json, Value};
use std::{io::Cursor, sync::Arc};

const FORMATS: [ImageFormat; 3] = [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP];

fn synthetic_exif(orientation: u8) -> Vec<u8> {
    fn entry(out: &mut Vec<u8>, tag: u16, ty: u16, count: u32, value: u32) {
        out.extend(tag.to_le_bytes());
        out.extend(ty.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend(value.to_le_bytes());
    }
    let mut out = b"II\x2a\0\x08\0\0\0\x03\0".to_vec();
    entry(&mut out, 0x0112, 3, 1, orientation.into());
    entry(&mut out, 0x8769, 4, 1, 50); // Exif IFD
    entry(&mut out, 0x8825, 4, 1, 68); // GPS IFD
    out.extend([0; 4]);
    out.extend(1u16.to_le_bytes());
    entry(&mut out, 0xa431, 2, 12, 122); // BodySerialNumber
    out.extend([0; 4]);
    out.extend(2u16.to_le_bytes());
    entry(&mut out, 1, 2, 2, b'N'.into());
    entry(&mut out, 2, 5, 3, 98); // GPSLatitude
    out.extend([0; 4]);
    for n in [12u32, 34, 56] {
        out.extend(n.to_le_bytes());
        out.extend(1u32.to_le_bytes());
    }
    assert_eq!(out.len(), 122);
    out.extend(b"TEST-CAMERA\0");
    out
}

fn photo(format: ImageFormat, orientation: u8) -> Vec<u8> {
    photo_with_profile(format, orientation, None)
}

fn photo_with_profile(format: ImageFormat, orientation: u8, icc: Option<&[u8]>) -> Vec<u8> {
    fn encode(mut encoder: impl ImageEncoder, orientation: u8, icc: Option<&[u8]>) {
        if let Some(profile) = icc {
            encoder.set_icc_profile(profile.to_vec()).unwrap();
        }
        encoder
            .set_exif_metadata(synthetic_exif(orientation))
            .unwrap();
        let pixels: Vec<u8> = (0..32 * 16)
            .flat_map(|i| {
                if i % 32 < 16 {
                    [230, 25, 10]
                } else {
                    [10, 25, 230]
                }
            })
            .collect();
        encoder
            .write_image(&pixels, 32, 16, image::ExtendedColorType::Rgb8)
            .unwrap();
    }
    let mut bytes = Vec::new();
    match format {
        ImageFormat::Jpeg => encode(
            image::codecs::jpeg::JpegEncoder::new(&mut bytes),
            orientation,
            icc,
        ),
        ImageFormat::Png => encode(
            image::codecs::png::PngEncoder::new(&mut bytes),
            orientation,
            icc,
        ),
        ImageFormat::WebP => encode(
            image::codecs::webp::WebPEncoder::new_lossless(&mut bytes),
            orientation,
            icc,
        ),
        _ => unreachable!(),
    }
    bytes
}

fn decoded(bytes: &[u8]) -> (Orientation, Vec<u8>, image::RgbImage) {
    let mut decoder = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .unwrap()
        .into_decoder()
        .unwrap();
    let orientation = decoder.orientation().unwrap();
    let exif = decoder.exif_metadata().unwrap().unwrap_or_default();
    (
        orientation,
        exif,
        image::DynamicImage::from_decoder(decoder)
            .unwrap()
            .into_rgb8(),
    )
}

#[test]
fn display_p3_is_removed_with_jpeg_app2_but_retained_in_png_and_webp() {
    fn profile(bytes: &[u8]) -> Option<Vec<u8>> {
        image::ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .unwrap()
            .into_decoder()
            .unwrap()
            .icc_profile()
            .unwrap()
    }
    let p3 = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    for format in FORMATS {
        let original = photo_with_profile(format, 6, Some(&p3));
        assert_eq!(profile(&original).as_ref(), Some(&p3), "{format:?}");
        let clean = strip(format.to_mime_type(), &original).unwrap().unwrap();
        let expected = (format != ImageFormat::Jpeg).then_some(&p3);
        assert_eq!(profile(&clean).as_ref(), expected, "{format:?}");
        // Decoded samples and orientation, not colour-managed appearance.
        let (direction, _, pixels) = decoded(&original);
        let (new_direction, _, new_pixels) = decoded(&clean);
        assert_eq!(direction, new_direction);
        assert_eq!(pixels, new_pixels);
    }
}

#[test]
fn only_orientation_survives_with_identical_pixels_and_no_second_notice() {
    for format in FORMATS {
        for orientation in 1..=8 {
            let original = photo(format, orientation);
            let mime = format.to_mime_type();
            let (direction, metadata, pixels) = decoded(&original);
            assert_eq!(direction.to_exif(), orientation, "{format:?}");
            assert_eq!(metadata, synthetic_exif(orientation));
            let clean = strip(mime, &original).unwrap().unwrap();
            assert_eq!(image::guess_format(&clean).unwrap(), format);
            let (new_direction, new_metadata, new_pixels) = decoded(&clean);
            assert_eq!(new_direction, direction, "{format:?}");
            assert_eq!(new_pixels, pixels);
            assert_eq!(new_pixels.dimensions(), (32, 16));
            if orientation == 1 {
                assert!(new_metadata.is_empty());
            } else {
                // Exactly one IFD0 entry (orientation) and no next IFD.
                assert_eq!(new_metadata.len(), 26);
                assert_eq!(&new_metadata[8..18], &[1, 0, 0x12, 1, 3, 0, 1, 0, 0, 0]);
                assert_eq!(new_metadata[18], orientation);
                assert_eq!(&new_metadata[19..], &[0; 7]);
            }
            assert!(!clean.windows(11).any(|w| w == b"TEST-CAMERA"));
            assert_eq!(strip(mime, &clean).unwrap(), None);
        }
    }
}

#[test]
fn jpeg_color_transform_is_rebuilt_without_app_flags() {
    let mut original = photo(ImageFormat::Jpeg, 6);
    original.splice(
        2..2,
        b"\xff\xee\0\x0eAdobe\0\x64\x80\0\0\0\x01".iter().copied(),
    );
    let clean = strip("image/jpeg", &original).unwrap().unwrap();
    assert_eq!(&clean[2..18], b"\xff\xee\0\x0eAdobe\0\x64\0\0\0\0\x01");
    assert_eq!(decoded(&clean).2, decoded(&original).2);
    assert_eq!(strip("image/jpeg", &clean).unwrap(), None);
}

#[test]
fn removes_comments_application_text_and_xmp_without_touching_other_formats() {
    let mut jpeg = photo(ImageFormat::Jpeg, 1);
    let mut extra = Vec::new();
    for (marker, text) in [
        (0xfe, &b"comment"[..]),
        (0xe1, b"http://ns.adobe.com/xap/1.0/\0<xmp/>"),
        (0xed, b"IPTC"),
    ] {
        extra.extend([0xff, marker]);
        extra.extend(((text.len() + 2) as u16).to_be_bytes());
        extra.extend(text);
    }
    jpeg.splice(2..2, extra);
    let mut png = photo(ImageFormat::Png, 1);
    let mut text = b"tEXtComment\0camera".to_vec();
    let mut chunk = ((text.len() - 4) as u32).to_be_bytes().to_vec();
    text.extend(crc32fast::hash(&text).to_be_bytes());
    chunk.extend(text);
    png.splice(33..33, chunk); // immediately after IHDR
    let mut webp = photo(ImageFormat::WebP, 1);
    assert_eq!(&webp[12..16], b"VP8X");
    webp[20] |= 4;
    webp.extend(b"XMP \x07\0\0\0<xmp/> \0");
    let size = (webp.len() - 8) as u32;
    webp[4..8].copy_from_slice(&size.to_le_bytes());
    for (format, input) in FORMATS.into_iter().zip([jpeg, png, webp]) {
        let mime = format.to_mime_type();
        let clean = strip(mime, &input).unwrap().unwrap();
        assert_eq!(clean, strip(mime, &photo(format, 1)).unwrap().unwrap());
    }
    assert_eq!(strip("text/plain", b"ordinary text").unwrap(), None);
}

struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture(strip_metadata: bool) -> (Scratch, Arc<Daemon>, Store) {
    let root =
        Scratch(std::env::temp_dir().join(format!("formless-photos-{}", uuid::Uuid::new_v4())));
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let mut cfg = Config::default();
    assert!(cfg.daemon.strip_photo_metadata);
    cfg.daemon.strip_photo_metadata = strip_metadata;
    cfg.naming.enabled = false;
    cfg.save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    (root, daemon, store)
}

fn provider_image(store: &Store, messages: &[Value], image_max_px: u32) -> String {
    let provider = Provider::new(
        ProviderCfg {
            vision: Some(true),
            image_max_px,
            ..Default::default()
        },
        "fixture-key".into(),
    )
    .unwrap()
    .with_attachment_snapshot(store, messages)
    .unwrap();
    let projected = provider.prepare_attachments(messages, "fixture");
    projected[0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|p| p["image_url"]["url"].as_str())
        .unwrap()
        .into()
}

#[tokio::test]
async fn intake_storage_chips_and_provider_share_one_sanitized_copy() {
    let (root, daemon, store) = fixture(true);
    let work = root.0.join("work");
    std::fs::create_dir(&work).unwrap();
    for (index, format) in [
        ImageFormat::Jpeg,
        ImageFormat::Png,
        ImageFormat::WebP,
        ImageFormat::Jpeg,
    ]
    .into_iter()
    .enumerate()
    {
        let sid = store.create_session(None).unwrap().id;
        let mime = format.to_mime_type();
        let source = photo(format, 6);
        let clean = strip(mime, &source).unwrap().unwrap();
        let request = match index {
            // CLI --attach and clipboard paste use the same direct request.
            0 | 1 => Request::AttachFile {
                session_id: sid.clone(),
                name: if index == 0 {
                    "photo.jpg"
                } else {
                    "pasted-image-1.png"
                }
                .into(),
                data_b64: STANDARD.encode(&source),
                mime: None,
            },
            2 => {
                std::fs::write(work.join("photo.webp"), &source).unwrap();
                Request::AttachPath {
                    session_id: sid.clone(),
                    path: "photo.webp".into(),
                    root: Some(work.to_string_lossy().into_owned()),
                }
            }
            _ => {
                let start = daemon
                    .handle(Request::AttachBegin {
                        session_id: sid.clone(),
                        name: "upload.jpg".into(),
                        bytes: source.len() as u64,
                        mime: None,
                    })
                    .await
                    .unwrap();
                let upload_id = start["upload_id"].as_str().unwrap().to_string();
                for (index, part) in source.chunks(256).enumerate() {
                    daemon
                        .handle(Request::AttachChunk {
                            upload_id: upload_id.clone(),
                            index: index as u64,
                            data_b64: STANDARD.encode(part),
                        })
                        .await
                        .unwrap();
                }
                Request::AttachFinish { upload_id }
            }
        };
        let response = daemon.handle(request).await.unwrap();
        let inventory = daemon
            .handle(Request::ListPendingAttachments {
                session_id: sid.clone(),
            })
            .await
            .unwrap();
        let held = &inventory["attachments"][0];
        for value in [&response, held] {
            assert_eq!(value["metadata_notice"], "photo metadata stripped");
            assert_eq!(value["mime"], mime);
            assert_eq!(value["bytes"], clean.len());
            assert_eq!(
                crate::daemon::attachment_source_bytes(value),
                Some(source.len() as u64)
            );
        }
        assert_eq!(
            std::fs::read(held["path"].as_str().unwrap()).unwrap(),
            clean
        );
        if index == 2 {
            assert_eq!(std::fs::read(work.join("photo.webp")).unwrap(), source);
        }
        if index == 3 {
            assert_eq!(
                std::fs::read_dir(root.0.join("data/artifacts/.uploads"))
                    .unwrap()
                    .count(),
                0
            );
        }
        let msg = store
            .append_message_meta(
                &sid,
                "user",
                "look",
                Some(json!({"attachments":[held]}).to_string()),
            )
            .unwrap();
        let messages = vec![crate::storage::provider_message(&msg)];
        assert_eq!(
            provider_image(&store, &messages, 0),
            format!("data:{mime};base64,{}", STANDARD.encode(&clean))
        );
        let resized = provider_image(&store, &messages, 16);
        let bytes = STANDARD.decode(resized.split_once(',').unwrap().1).unwrap();
        let (orientation, metadata, pixels) = decoded(&bytes);
        assert_eq!(orientation, Orientation::NoTransforms);
        assert!(metadata.is_empty());
        assert_eq!(pixels.dimensions(), (8, 16));
        assert!(pixels[(3, 2)][0] > 180 && pixels[(3, 13)][2] > 180);
    }
}

#[tokio::test]
async fn sanitized_photo_reused_in_history_and_fork_uses_the_registered_size() {
    let (_root, daemon, store) = fixture(true);
    let source = photo(ImageFormat::Png, 6);
    let clean = strip("image/png", &source).unwrap().unwrap();
    assert!(clean.len() < source.len());
    let sid = store.create_session(None).unwrap().id;
    daemon
        .handle(Request::AttachFile {
            session_id: sid.clone(),
            name: "photo.png".into(),
            mime: None,
            data_b64: STANDARD.encode(&source),
        })
        .await
        .unwrap();
    let held = store.take_pending_attachments(&sid).unwrap();
    assert_eq!(held.len(), 1);
    let photo = &held[0];
    let (owner, path, size) = store
        .get_artifact(photo["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(owner.as_ref(), Some(&sid));
    assert_eq!(std::fs::read(path).unwrap(), clean);
    assert_eq!(size, clean.len() as i64);
    assert_eq!(photo["bytes"], clean.len());
    assert_eq!(photo["source_bytes"], source.len());

    for count in [8, 9] {
        store
            .append_message_meta(
                &sid,
                "user",
                "view photos",
                Some(json!({"attachments": vec![photo; count]}).to_string()),
            )
            .unwrap();
    }
    let fork = store.fork_session(&sid, None, None).unwrap().unwrap();
    let expected = format!("data:image/png;base64,{}", STANDARD.encode(&clean));
    for session in [sid, fork.id] {
        let history: Vec<_> = store
            .list_messages(&session)
            .unwrap()
            .iter()
            .map(crate::storage::provider_message)
            .collect();
        let provider = Provider::new(
            ProviderCfg {
                vision: Some(true),
                image_max_px: 0,
                ..Default::default()
            },
            "fixture-key".into(),
        )
        .unwrap()
        .with_attachment_snapshot(&store, &history)
        .unwrap();
        for _ in 0..2 {
            let projected = provider.prepare_attachments(&history, "fixture");
            let images: Vec<_> = projected
                .iter()
                .flat_map(|m| m["content"].as_array().unwrap())
                .filter_map(|p| p["image_url"]["url"].as_str())
                .collect();
            assert_eq!(images, vec![expected.as_str(); 16]);
        }
    }
}

#[tokio::test]
async fn explicit_daemon_opt_out_keeps_original_without_notice() {
    let (_root, daemon, store) = fixture(false);
    let source = photo(ImageFormat::Png, 6);
    let sid = store.create_session(None).unwrap().id;
    let reply = daemon
        .handle(Request::AttachFile {
            session_id: sid.clone(),
            name: "photo.png".into(),
            mime: None,
            data_b64: STANDARD.encode(&source),
        })
        .await
        .unwrap();
    assert!(reply.get("metadata_notice").is_none());
    assert_eq!(reply["bytes"], source.len());
    let held = store.pending_attachments(&sid).unwrap();
    assert!(held[0].get("metadata_notice").is_none());
    assert_eq!(
        std::fs::read(held[0]["path"].as_str().unwrap()).unwrap(),
        source
    );
}
