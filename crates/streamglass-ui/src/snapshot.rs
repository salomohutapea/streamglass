//! Screenshot fingerprints for layout regression tests.
//!
//! A fingerprint is the average brightness of each cell of a coarse grid laid over a
//! screenshot. Moving a card, changing padding or overlapping two controls shifts the cells
//! around the change, while one-pixel text smoothing does not, so a committed fingerprint
//! catches layout regressions without storing full images.

use std::fmt::Write as _;

/// Cells across and down every fingerprint.
pub const GRID_COLUMNS: usize = 96;
pub const GRID_ROWS: usize = 60;

/// Largest average brightness change (0-255) across the whole screenshot that still passes.
pub const MEAN_TOLERANCE: f32 = 0.35;
/// Largest brightness change (0-255) of any single cell that still passes.
pub const CELL_TOLERANCE: u8 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    cells: Vec<u8>,
}

/// How far a screenshot is from its committed fingerprint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Difference {
    pub mean: f32,
    pub worst_cell: u8,
    /// Grid column and row of the worst cell, to point a reviewer at the change.
    pub worst_at: (usize, usize),
}

impl Difference {
    #[must_use]
    pub fn is_within_tolerance(&self) -> bool {
        self.mean <= MEAN_TOLERANCE && self.worst_cell <= CELL_TOLERANCE
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotError {
    /// The image has no pixels or its buffer is shorter than its size says.
    BadImage,
    /// The stored fingerprint is not a fingerprint of this grid size.
    BadFingerprint,
}

impl Fingerprint {
    /// Fingerprint of an RGBA8 image.
    ///
    /// # Errors
    /// [`SnapshotError::BadImage`] for an empty image or a short buffer.
    pub fn from_rgba(width: usize, height: usize, rgba: &[u8]) -> Result<Self, SnapshotError> {
        if width == 0 || height == 0 || rgba.len() < width * height * 4 {
            return Err(SnapshotError::BadImage);
        }
        let mut sums = vec![0u64; GRID_COLUMNS * GRID_ROWS];
        let mut counts = vec![0u64; GRID_COLUMNS * GRID_ROWS];
        for y in 0..height {
            let row = y * GRID_ROWS / height;
            for x in 0..width {
                let column = x * GRID_COLUMNS / width;
                let at = (y * width + x) * 4;
                let (r, g, b) = (
                    u64::from(rgba[at]),
                    u64::from(rgba[at + 1]),
                    u64::from(rgba[at + 2]),
                );
                let cell = row * GRID_COLUMNS + column;
                sums[cell] += (r * 299 + g * 587 + b * 114) / 1000;
                counts[cell] += 1;
            }
        }
        let cells = sums
            .iter()
            .zip(&counts)
            .map(|(sum, count)| u8::try_from(sum / count.max(&1)).unwrap_or(u8::MAX))
            .collect();
        Ok(Self { cells })
    }

    /// Compare with a committed fingerprint.
    #[must_use]
    pub fn compare(&self, expected: &Self) -> Difference {
        let mut total = 0u64;
        let mut worst = (0u8, 0usize);
        for (ix, (a, b)) in self.cells.iter().zip(&expected.cells).enumerate() {
            let delta = a.abs_diff(*b);
            total += u64::from(delta);
            if delta > worst.0 {
                worst = (delta, ix);
            }
        }
        Difference {
            mean: total as f32 / self.cells.len().max(1) as f32,
            worst_cell: worst.0,
            worst_at: (worst.1 % GRID_COLUMNS, worst.1 / GRID_COLUMNS),
        }
    }

    /// Text form stored next to the tests: one hex line per grid row.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut out = String::with_capacity(self.cells.len() * 2 + GRID_ROWS);
        for row in self.cells.chunks(GRID_COLUMNS) {
            for cell in row {
                let _ = write!(out, "{cell:02x}");
            }
            out.push('\n');
        }
        out
    }

    /// # Errors
    /// [`SnapshotError::BadFingerprint`] when the text is not a full grid of hex pairs.
    pub fn from_text(text: &str) -> Result<Self, SnapshotError> {
        let mut cells = Vec::with_capacity(GRID_COLUMNS * GRID_ROWS);
        let mut rows = 0;
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let line = line.trim();
            if line.len() != GRID_COLUMNS * 2 {
                return Err(SnapshotError::BadFingerprint);
            }
            for pair in line.as_bytes().chunks(2) {
                let pair = std::str::from_utf8(pair).map_err(|_| SnapshotError::BadFingerprint)?;
                cells
                    .push(u8::from_str_radix(pair, 16).map_err(|_| SnapshotError::BadFingerprint)?);
            }
            rows += 1;
        }
        if rows != GRID_ROWS {
            return Err(SnapshotError::BadFingerprint);
        }
        Ok(Self { cells })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 960;
    const H: usize = 600;

    fn flat(value: u8) -> Vec<u8> {
        (0..W * H)
            .flat_map(|_| [value, value, value, 255])
            .collect()
    }

    fn with_block(
        mut image: Vec<u8>,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        value: u8,
    ) -> Vec<u8> {
        for row in y..y + h {
            for column in x..x + w {
                let at = (row * W + column) * 4;
                image[at..at + 3].copy_from_slice(&[value, value, value]);
            }
        }
        image
    }

    fn print(image: &[u8]) -> Fingerprint {
        Fingerprint::from_rgba(W, H, image).expect("valid image")
    }

    #[test]
    fn identical_screenshots_have_no_difference() {
        let a = print(&flat(20));
        let diff = a.compare(&print(&flat(20)));
        assert_eq!(diff.mean, 0.0);
        assert!(diff.is_within_tolerance());
    }

    #[test]
    fn a_moved_card_is_caught() {
        let before = print(&with_block(flat(20), 100, 100, 300, 200, 60));
        let after = print(&with_block(flat(20), 100, 120, 300, 200, 60));
        assert!(!after.compare(&before).is_within_tolerance());
    }

    #[test]
    fn a_card_that_grows_into_its_neighbour_is_caught() {
        let apart = with_block(
            with_block(flat(20), 100, 100, 200, 200, 60),
            340,
            100,
            200,
            200,
            60,
        );
        let touching = with_block(
            with_block(flat(20), 100, 100, 240, 200, 60),
            340,
            100,
            200,
            200,
            60,
        );
        assert!(
            !print(&touching)
                .compare(&print(&apart))
                .is_within_tolerance()
        );
    }

    #[test]
    fn a_single_pixel_of_text_smoothing_is_ignored() {
        let base = flat(20);
        let noisy = with_block(base.clone(), 500, 300, 1, 1, 255);
        assert!(print(&noisy).compare(&print(&base)).is_within_tolerance());
    }

    #[test]
    fn the_worst_cell_points_at_the_change() {
        let base = print(&flat(20));
        let changed = print(&with_block(flat(20), 480, 300, 80, 80, 200));
        let diff = changed.compare(&base);
        let (column, row) = diff.worst_at;
        assert!((48..58).contains(&column), "column {column}");
        assert!((30..38).contains(&row), "row {row}");
    }

    #[test]
    fn text_form_round_trips() {
        let original = print(&with_block(flat(30), 10, 10, 400, 300, 90));
        let parsed = Fingerprint::from_text(&original.to_text()).expect("parses");
        assert_eq!(parsed, original);
    }

    #[test]
    fn damaged_text_is_rejected() {
        assert_eq!(
            Fingerprint::from_text("zz"),
            Err(SnapshotError::BadFingerprint)
        );
        let short = "00".repeat(GRID_COLUMNS);
        assert_eq!(
            Fingerprint::from_text(&short),
            Err(SnapshotError::BadFingerprint)
        );
    }

    #[test]
    fn empty_or_short_images_are_rejected() {
        assert_eq!(
            Fingerprint::from_rgba(0, 10, &[]),
            Err(SnapshotError::BadImage)
        );
        assert_eq!(
            Fingerprint::from_rgba(10, 10, &[0; 8]),
            Err(SnapshotError::BadImage)
        );
    }
}
