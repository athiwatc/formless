//! Strip camera metadata at the daemon's shared attachment boundary (#854).
//! Walk bounded container records, not pixels: no image-sized decode, quality
//! loss, animation flattening, or unbounded allocation from chunk lengths.

use anyhow::{ensure, Context, Result};
use image::metadata::Orientation;

const INVALID: &str = "cannot safely strip photo metadata; re-export the image and attach it again";
pub(crate) const NOTICE: &str = "photo metadata stripped";

pub(crate) fn supported(mime: &str) -> bool {
    matches!(mime, "image/jpeg" | "image/png" | "image/webp")
}

/// Only report a removal if the stored bytes actually changed.
pub(crate) fn strip(mime: &str, bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::with_capacity(bytes.len());
    match mime {
        "image/jpeg" => jpeg(bytes, &mut out)?,
        "image/png" => png(bytes, &mut out)?,
        "image/webp" => webp(bytes, &mut out)?,
        _ => return Ok(None),
    }
    ensure!(out.len() <= bytes.len(), INVALID);
    Ok((out != bytes).then_some(out))
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (data, rest) = input.split_at_checked(n).context(INVALID)?;
    *input = rest;
    Ok(data)
}

fn field<const N: usize>(input: &mut &[u8]) -> Result<[u8; N]> {
    take(input, N)?.try_into().context(INVALID)
}

/// A new TIFF with a single SHORT in IFD0 and no links to GPS, other IFDs
/// or thumbnails. Do not copy even padding from the original metadata.
fn orientation_only(exif: &[u8]) -> Option<[u8; 26]> {
    let raw = exif.strip_prefix(b"Exif\0\0").unwrap_or(exif);
    let orientation = Orientation::from_exif_chunk(raw)?;
    if orientation == Orientation::NoTransforms {
        return None;
    }
    let mut tiff = *b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\0\0\0\0\0\0\0\0";
    tiff[18] = orientation.to_exif();
    Some(tiff)
}

fn jpeg(mut data: &[u8], out: &mut Vec<u8>) -> Result<()> {
    ensure!(take(&mut data, 2)? == b"\xff\xd8", INVALID);
    out.extend_from_slice(b"\xff\xd8");
    let mut scan = false;
    loop {
        if scan {
            // Entropy data ends at a marker. Stuffed FF and restart markers
            // remain part of the scan; progressive images have multiple scans.
            let n = data.iter().position(|&b| b == 0xff).context(INVALID)?;
            out.extend_from_slice(take(&mut data, n)?);
        }
        let record = data;
        ensure!(field::<1>(&mut data)? == [0xff], INVALID);
        let marker = loop {
            let [byte] = field(&mut data)?;
            if byte != 0xff {
                break byte;
            }
        };
        match marker {
            0xd9 => {
                out.extend_from_slice(b"\xff\xd9");
                return Ok(());
            }
            0 | 0xd0..=0xd7 if scan => {}
            0x01 => {}
            _ => {
                let size = u16::from_be_bytes(field(&mut data)?);
                let payload = take(&mut data, size.checked_sub(2).context(INVALID)? as usize)?;
                scan = marker == 0xda || (scan && marker == 0xdc);
                if matches!(marker, 0xe0..=0xef | 0xfe) {
                    if marker == 0xe1 && payload.starts_with(b"Exif\0\0") {
                        if let Some(tiff) = orientation_only(payload) {
                            out.extend_from_slice(b"\xff\xe1\0\x22Exif\0\0");
                            out.extend_from_slice(&tiff);
                        }
                    } else if marker == 0xee && payload.starts_with(b"Adobe") {
                        // APP14's colour transform can decide how to decode the
                        // pixels (notably CMYK vs YCCK). Rebuild only that hint.
                        if let Some(transform @ 0..=2) = payload.get(11).copied() {
                            out.extend_from_slice(b"\xff\xee\0\x0eAdobe\0\x64\0\0\0\0");
                            out.push(transform);
                        }
                    }
                    continue;
                }
            }
        }
        out.extend_from_slice(&record[..record.len() - data.len()]);
    }
}

fn png(mut data: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let signature = take(&mut data, 8)?;
    ensure!(signature == b"\x89PNG\r\n\x1a\n", INVALID);
    out.extend_from_slice(signature);
    loop {
        let record = data;
        let size = u32::from_be_bytes(field(&mut data)?) as usize;
        let kind = take(&mut data, 4)?;
        let payload = take(&mut data, size)?;
        take(&mut data, 4)?; // CRC
        match kind {
            b"tEXt" | b"iTXt" | b"zTXt" | b"tIME" => continue,
            b"eXIf" => {
                if let Some(tiff) = orientation_only(payload) {
                    out.extend_from_slice(&(tiff.len() as u32).to_be_bytes());
                    let start = out.len();
                    out.extend_from_slice(kind);
                    out.extend_from_slice(&tiff);
                    let crc = crc32fast::hash(&out[start..]);
                    out.extend_from_slice(&crc.to_be_bytes());
                }
            }
            _ => {
                out.extend_from_slice(&record[..record.len() - data.len()]);
                if kind == b"IEND" {
                    return Ok(());
                }
            }
        }
    }
}

fn webp(mut input: &[u8], out: &mut Vec<u8>) -> Result<()> {
    ensure!(take(&mut input, 4)? == b"RIFF", INVALID);
    let size = u32::from_le_bytes(field(&mut input)?) as usize;
    let mut data = take(&mut input, size)?;
    ensure!(take(&mut data, 4)? == b"WEBP", INVALID);
    out.extend_from_slice(b"RIFF\0\0\0\0WEBP");
    let mut flags = None;
    let mut has_exif = false;
    while !data.is_empty() {
        let record = data;
        let kind = take(&mut data, 4)?;
        let size = u32::from_le_bytes(field(&mut data)?) as usize;
        let payload = take(&mut data, size)?;
        take(&mut data, size % 2)?; // RIFF word alignment
        match kind {
            b"XMP " => continue,
            b"EXIF" => {
                if let Some(tiff) = orientation_only(payload) {
                    out.extend_from_slice(kind);
                    out.extend_from_slice(&(tiff.len() as u32).to_le_bytes());
                    out.extend_from_slice(&tiff);
                    has_exif = true;
                }
            }
            _ => {
                if kind == b"VP8X" {
                    ensure!(payload.len() == 10, INVALID);
                    flags = Some(out.len() + 8);
                }
                out.extend_from_slice(&record[..record.len() - data.len()]);
            }
        }
    }
    if let Some(i) = flags {
        out[i] &= !(0x08 | 0x04); // EXIF and XMP
        if has_exif {
            out[i] |= 0x08;
        }
    }
    let size = u32::try_from(out.len() - 8)?;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    Ok(())
}

#[cfg(test)]
#[path = "photo_metadata_tests.rs"]
mod tests;
