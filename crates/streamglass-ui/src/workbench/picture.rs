//! A device picture decoded for the GPU, shared by the sections that show the screen.

use std::sync::Arc;

use gpui_kit::RenderImage;
use image::Frame;

use crate::bridge::BridgeError;

/// A decoded screen picture ready to draw, with its size in pixels.
pub struct Picture {
    pub image: Arc<RenderImage>,
    pub width: u32,
    pub height: u32,
}

impl Picture {
    #[must_use]
    pub fn from_pixels(width: u32, height: u32, pixels: Vec<u8>) -> Option<Self> {
        let buffer = image::RgbaImage::from_raw(width, height, pixels)?;
        Some(Self {
            image: Arc::new(RenderImage::new([Frame::new(buffer)])),
            width,
            height,
        })
    }

    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

/// Decode PNG bytes into the blue-first pixel order the GPU wants.
pub fn decode(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), BridgeError> {
    let mut rgba = image::load_from_memory(bytes)
        .map_err(|e| BridgeError::Io(format!("The screen picture could not be read: {e}")))?
        .into_rgba8();
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok((rgba.width(), rgba.height(), rgba.into_raw()))
}

/// Read a frame file and decode it; runs off the UI thread.
pub fn load(path: &std::path::Path) -> Result<(u32, u32, Vec<u8>), BridgeError> {
    decode(&std::fs::read(path).map_err(|e| BridgeError::Io(e.to_string()))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(pixel: [u8; 4]) -> Vec<u8> {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(1, 1, image::Rgba(pixel))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        png
    }

    #[test]
    fn decode_turns_png_into_bgra() {
        let (w, h, pixels) = decode(&png([10, 20, 30, 255])).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(pixels, vec![30, 20, 10, 255]);
    }

    #[test]
    fn broken_pictures_give_a_plain_error() {
        let error = decode(b"not a picture").unwrap_err();
        assert!(error.to_string().contains("could not be read"));
    }

    #[test]
    fn a_picture_needs_the_right_amount_of_pixels() {
        assert!(Picture::from_pixels(2, 2, vec![0; 16]).is_some());
        assert!(Picture::from_pixels(2, 2, vec![0; 3]).is_none());
    }
}
