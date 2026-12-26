use super::{Error, Result};
use image::{
    ExtendedColorType, ImageFormat, ImageReader, RgbImage, codecs::jpeg::JpegEncoder, imageops,
};
use std::io::{self, Cursor, Write};

pub const MAX_BYTES: usize = 2 * 1024 * 1024;
pub(super) const LARGE: usize = 640 * 360 * 3;

struct Limited(Vec<u8>);
impl Write for Limited {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_BYTES - self.0.len() {
            return Err(io::Error::other("JPEG limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode(rgb: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    let mut bytes = Limited(Vec::new());
    JpegEncoder::new_with_quality(&mut bytes, quality)
        .encode(rgb, width, height, ExtendedColorType::Rgb8)
        .map_err(|_| Error::Image)?;
    if bytes.0.is_empty() {
        return Err(Error::Image);
    }
    Ok(bytes.0)
}
pub(super) fn jpeg(rgb: &[u8]) -> Result<Vec<u8>> {
    if rgb.len() != LARGE {
        return Err(Error::Image);
    }
    encode(rgb, 640, 360, 90)
}

fn decode(bytes: &[u8]) -> Result<RgbImage> {
    if bytes.len() > MAX_BYTES || !bytes.ends_with(&[0xff, 0xd9]) {
        return Err(Error::Image);
    }
    let reader = || ImageReader::with_format(Cursor::new(bytes), ImageFormat::Jpeg);
    if reader().into_dimensions().map_err(|_| Error::Image)? != (640, 360) {
        return Err(Error::Image);
    }
    Ok(reader().decode().map_err(|_| Error::Image)?.into_rgb8())
}

/// Columns of a sheet with this many panels.
pub fn sheet_columns(panels: usize) -> usize {
    match panels {
        0 | 1 => 1,
        2..=4 => 2,
        _ => 4,
    }
}
/// Blocking CPU operation. R6 must gate all panels before dispatch to a blocking pool.
pub fn contact_sheet(panels: &[&[u8]]) -> Result<Vec<u8>> {
    let n = panels.len() as u32;
    if !(1..=8).contains(&n) {
        return Err(Error::Image);
    }
    let cols = sheet_columns(panels.len()) as u32;
    let mut sheet = RgbImage::new(cols * 640, n.div_ceil(cols) * 360);
    for (i, bytes) in panels.iter().enumerate() {
        let idx = i as u32;
        imageops::replace(
            &mut sheet,
            &decode(bytes)?,
            (idx % cols * 640).into(),
            (idx / cols * 360).into(),
        );
    }
    for quality in [90, 75, 55] {
        if let Ok(data) = encode(&sheet, sheet.width(), sheet.height(), quality) {
            return Ok(data);
        }
    }
    Err(Error::Image)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_and_over_capacity() {
        for bad in [&[][..], &[1, 2, 3], &vec![0; MAX_BYTES + 1]] {
            assert!(contact_sheet(&[bad]).is_err());
        }
        assert!(jpeg(&[0]).is_err());
        assert!(contact_sheet(&[]).is_err());
        assert!(contact_sheet(&[&[][..]; 9]).is_err());
        assert!(contact_sheet(&[&encode(&[0; 3], 1, 1, 90).unwrap()]).is_err());
    }
    #[test]
    fn eight_panels() {
        let frame = jpeg(&vec![120; LARGE]).unwrap();
        let sheet = contact_sheet(&[frame.as_slice(); 8]).unwrap();
        assert!(sheet.len() <= MAX_BYTES);
        assert_eq!(
            ImageReader::with_format(Cursor::new(sheet), ImageFormat::Jpeg)
                .into_dimensions()
                .unwrap(),
            (2560, 720)
        );
    }
}
