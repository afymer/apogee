use crate::SolveError;

/// Single-channel 16-bit image, row-major, ready for star extraction.
///
/// Kept as `u16` on purpose: a full-size `f32` copy of a 24 MP frame would cost ~96 MB on
/// a 1 GB Raspberry Pi 3B+.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LumaImage {
    width: u32,
    height: u32,
    pixels: Vec<u16>,
}

impl LumaImage {
    pub fn new(width: u32, height: u32, pixels: Vec<u16>) -> Result<Self, SolveError> {
        if width == 0 || height == 0 {
            return Err(SolveError::InvalidImage(format!(
                "empty dimensions {width}x{height}"
            )));
        }
        let expected = width as usize * height as usize;
        if pixels.len() != expected {
            return Err(SolveError::InvalidImage(format!(
                "expected {expected} pixels for {width}x{height}, got {}",
                pixels.len()
            )));
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn pixels(&self) -> &[u16] {
        &self.pixels
    }

    /// Returns the pixel at `(x, y)`, or `None` outside the image.
    pub fn get(&self, x: u32, y: u32) -> Option<u16> {
        (x < self.width && y < self.height)
            .then(|| self.pixels[y as usize * self.width as usize + x as usize])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_mismatched_buffer() {
        assert!(matches!(
            LumaImage::new(4, 4, vec![0; 15]),
            Err(SolveError::InvalidImage(_))
        ));
        assert!(matches!(
            LumaImage::new(0, 4, vec![]),
            Err(SolveError::InvalidImage(_))
        ));
    }

    #[test]
    fn indexes_row_major() {
        let image = LumaImage::new(3, 2, vec![0, 1, 2, 3, 4, 5]).unwrap();
        assert_eq!(image.get(2, 0), Some(2));
        assert_eq!(image.get(0, 1), Some(3));
        assert_eq!(image.get(3, 0), None);
        assert_eq!(image.get(0, 2), None);
    }
}
