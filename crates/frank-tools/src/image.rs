//! What a `read` of an image file makes of its bytes: the kind and size read from the header,
//! and the pixels sized for a vision model's context.
//!
//! Source: a reference harness's image-resize.ts at a pinned commit
//! (`resizeImage`, `formatDimensionNote`) and `packages/coding-agent/src/utils/image-loading.ts`
//! (`loadImageInput`'s text note). Reshaped for Frank: the decode, scale and re-encode use the
//! `image` crate instead of Bun's native decoder, only the four formats `read` attaches are
//! recognised, and the note names the model's text-only case instead of offering a `?q=` vision
//! round trip Frank has no tool for.

use std::io::Cursor;

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use frank_fmt::truncate::format_size;
use image::{DynamicImage, ImageFormat, ImageReader};
use sha2::{Digest, Sha256};

/// The formats `read` attaches, with the MIME type the model is told about. A file whose magic
/// number names any other format is binary, not an image this tool hands to a model.
const FORMATS: &[(ImageFormat, &str)] = &[
    (ImageFormat::Png, "image/png"),
    (ImageFormat::Jpeg, "image/jpeg"),
    (ImageFormat::Gif, "image/gif"),
    (ImageFormat::WebP, "image/webp"),
];

/// An image file's kind and pixel size, read from its header alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub mime_type: &'static str,
    pub width: u32,
    pub height: u32,
}

/// The image block a read attaches, and what its note says about the pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attached {
    /// The encoded image, base64, as `ImageContent` carries it.
    pub data: String,
    pub mime_type: &'static str,
    pub width: u32,
    pub height: u32,
    /// Bytes of the encoded block the model receives, not of the file.
    pub bytes: usize,
}

/// The image kind and pixel size in `bytes`, or `None` when the bytes are not one of the four
/// formats `read` attaches. Only the header is read, so a file that is not an image costs a
/// magic-number check.
pub fn probe(bytes: &[u8]) -> Option<Probe> {
    let format = image::guess_format(bytes).ok()?;
    let mime_type = FORMATS
        .iter()
        .find(|(kind, _)| *kind == format)
        .map(|(_, mime)| *mime)?;
    let (width, height) = ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .ok()?;
    (width > 0 && height > 0).then_some(Probe {
        mime_type,
        width,
        height,
    })
}

/// The image at `max_dimension` on its longest edge, base64. An image already that size or
/// smaller is passed through untouched, byte for byte. `0` leaves every image untouched.
///
/// A JPEG stays a JPEG, re-encoded at `jpeg_quality` (`read.jpegQuality`). Every other kind is re-encoded as PNG,
/// which is lossless, so a scaled GIF or WebP keeps its transparency and the model never
/// receives a format a provider refuses.
///
/// A block over `max_block_bytes` of base64 is an error, whatever its pixel size: a provider
/// refuses it, and an image in the history fails every later turn.
pub fn attach(
    bytes: &[u8],
    probe: &Probe,
    max_dimension: u32,
    max_block_bytes: usize,
    jpeg_quality: u8,
) -> Result<Attached> {
    let attached = scaled(bytes, probe, max_dimension, jpeg_quality)?;
    ensure!(
        attached.data.len() <= max_block_bytes,
        "the encoded image is {} at {}x{}, over the {} `read.maxImageBlockBytes` limit",
        format_size(attached.data.len()),
        attached.width,
        attached.height,
        format_size(max_block_bytes)
    );
    Ok(attached)
}

fn scaled(bytes: &[u8], probe: &Probe, max_dimension: u32, jpeg_quality: u8) -> Result<Attached> {
    let longest = probe.width.max(probe.height);
    if max_dimension == 0 || longest <= max_dimension {
        return Ok(Attached {
            data: BASE64.encode(bytes),
            mime_type: probe.mime_type,
            width: probe.width,
            height: probe.height,
            bytes: bytes.len(),
        });
    }
    let decoded = image::load_from_memory(bytes)
        .with_context(|| format!("cannot decode a {} image", probe.mime_type))?;
    // The decoded size is the truth here: a header can claim a size the pixels do not have.
    let (width, height) = fit(decoded.width(), decoded.height(), max_dimension);
    let scaled = decoded.resize_exact(width, height, image::imageops::FilterType::Triangle);
    encode(&scaled, probe.mime_type, jpeg_quality)
}

/// `width`x`height` scaled so the longest edge is `max_dimension`, both edges at least 1.
fn fit(width: u32, height: u32, max_dimension: u32) -> (u32, u32) {
    let longest = u64::from(width.max(height));
    let scale = |side: u32| {
        let scaled = u64::from(side) * u64::from(max_dimension) / longest;
        u32::try_from(scaled.max(1)).unwrap_or(u32::MAX)
    };
    (scale(width), scale(height))
}

fn encode(image: &DynamicImage, mime_type: &'static str, jpeg_quality: u8) -> Result<Attached> {
    let (bytes, mime_type) = if mime_type == "image/jpeg" {
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, jpeg_quality)
            .encode_image(image)
            .context("cannot encode the scaled JPEG")?;
        (bytes, "image/jpeg")
    } else {
        let mut out = Cursor::new(Vec::new());
        image
            .write_to(&mut out, ImageFormat::Png)
            .context("cannot encode the scaled image as PNG")?;
        (out.into_inner(), "image/png")
    };
    Ok(Attached {
        data: BASE64.encode(&bytes),
        mime_type,
        width: image.width(),
        height: image.height(),
        bytes: bytes.len(),
    })
}

/// A pasted image as the transcript draws it: its full size, its encoded payload size, and an RGB8
/// thumbnail that fits `thumb_w` by `thumb_h` pixels. `rgb` is empty when the card has no room for
/// a thumbnail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptCard {
    pub width: u32,
    pub height: u32,
    /// Decoded payload length in bytes.
    pub bytes: u64,
    pub mime: String,
    pub rgb: Vec<u8>,
    pub thumb_w: u16,
    pub thumb_h: u16,
    /// The whole image as PNG, base64: the input as is when it is PNG, else the decoded image
    /// re-encoded. Empty when no PNG is available; the card then paints as half-cells.
    pub png_base64: String,
    /// The SHA-256 of the PNG bytes, lowercase hex: the id Tern's blob cache keeps them under. Empty when
    /// `png_base64` is empty.
    pub blob_id: String,
}

/// The card for a base64 image: the full decoded size, and a thumbnail at most `max_cols` wide and
/// `max_rows * 2` pixels tall (two pixels per half-cell row). The scaler is this file; the
/// capability split follows a reference harness's terminal-image.ts. `None` when the base64 or
/// the image does not decode. Zero `max_cols` or `max_rows` returns the size with no thumbnail.
pub fn transcript_card(
    data_b64: &str,
    mime: &str,
    max_cols: u16,
    max_rows: u16,
) -> Option<TranscriptCard> {
    let bytes = BASE64.decode(data_b64).ok()?;
    let decoded = image::load_from_memory(&bytes).ok()?;
    let png_base64 = png_base64(data_b64, mime, &decoded);
    let blob_id = blob_id(&png_base64);
    let mut card = TranscriptCard {
        width: decoded.width(),
        height: decoded.height(),
        bytes: u64::try_from(bytes.len()).ok()?,
        mime: mime.to_owned(),
        rgb: Vec::new(),
        thumb_w: 0,
        thumb_h: 0,
        png_base64,
        blob_id,
    };
    if max_cols == 0 || max_rows == 0 {
        return Some(card);
    }
    let max_h = (u32::from(max_rows) * 2).min(u32::from(u16::MAX));
    let (thumb_w, thumb_h) = thumb_fit(card.width, card.height, u32::from(max_cols), max_h);
    let thumb = decoded
        .resize_exact(thumb_w, thumb_h, image::imageops::FilterType::Triangle)
        .to_rgb8();
    card.rgb = thumb.into_raw();
    card.thumb_w = u16::try_from(thumb_w).ok()?;
    card.thumb_h = u16::try_from(thumb_h).ok()?;
    Some(card)
}

/// The image as base64 PNG for a card's Kitty placement. A PNG input passes through as the base64
/// it came in; any other kind is re-encoded from `decoded`. An encode failure gives an empty string.
fn png_base64(data_b64: &str, mime: &str, decoded: &DynamicImage) -> String {
    // base64 of the PNG signature: the input passes through only when its bytes are PNG, whatever
    // the mime says.
    if mime == "image/png" && data_b64.starts_with("iVBORw0KGgo") {
        return data_b64.to_owned();
    }
    let mut out = Cursor::new(Vec::new());
    match decoded.write_to(&mut out, ImageFormat::Png) {
        Ok(()) => BASE64.encode(out.into_inner()),
        Err(_) => String::new(),
    }
}

/// The blob id of a base64 PNG: its bytes' SHA-256, lowercase hex. Empty when there are no bytes.
fn blob_id(png_base64: &str) -> String {
    match BASE64.decode(png_base64) {
        Ok(png) if !png.is_empty() => format!("{:x}", Sha256::digest(png)),
        _ => String::new(),
    }
}

/// `width`x`height` scaled to fit inside `max_w`x`max_h`, never enlarged, both edges at least 1.
fn thumb_fit(width: u32, height: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let ratio = (f64::from(max_w) / f64::from(width))
        .min(f64::from(max_h) / f64::from(height))
        .min(1.0);
    let side = |value: u32| ((f64::from(value) * ratio).round() as u32).max(1);
    (side(width), side(height))
}
