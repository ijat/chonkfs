//! The arithmetic of a volume's size figures, so the CLI and the apps show
//! the same numbers.

/// How many times smaller the image is than the data it holds
/// (`logical / image`); `None` when the image has no size.
#[must_use]
pub fn ratio(logical: u64, image: u64) -> Option<f64> {
    // Lossy above 2^53 bytes; the figure is for display.
    #[allow(clippy::cast_precision_loss)]
    (image != 0).then(|| logical as f64 / image as f64)
}

/// How much room the image saves: `logical - image`, 0 when the image is the
/// larger of the two.
#[must_use]
pub fn saved(logical: u64, image: u64) -> u64 {
    logical.saturating_sub(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_is_logical_over_image() {
        assert_eq!(ratio(300, 100), Some(3.0));
        assert_eq!(ratio(50, 100), Some(0.5));
        assert_eq!(ratio(0, 100), Some(0.0));
    }

    #[test]
    fn an_image_of_no_size_has_no_ratio() {
        assert_eq!(ratio(100, 0), None);
        assert_eq!(ratio(0, 0), None);
    }

    #[test]
    fn saved_never_goes_below_zero() {
        assert_eq!(saved(300, 100), 200);
        assert_eq!(saved(100, 300), 0);
        assert_eq!(saved(u64::MAX, 0), u64::MAX);
    }
}
