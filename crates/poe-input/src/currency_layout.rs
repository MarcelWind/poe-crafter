//! Default client-normalized positions for the supported currencies in the
//! standard Path of Exile currency tab.
//!
//! The currency tab is not a uniform grid: some currencies sit outside the
//! regular rows and columns. Store defaults as explicit per-currency points
//! rather than deriving them from a row/column model. `calibration.toml`
//! `[currency_layout.positions]` overrides these values, and the calibration
//! UI writes those overrides when a currency square is dragged.

use std::collections::BTreeMap;

use crate::calibration::NormPoint;

/// Default client-normalized positions for the supported currencies.
///
/// Captured from a 2560x1440 client. These are starting points; calibrate the
/// live game and save `[currency_layout.positions]` to override them.
pub fn currency_tab_supported_defaults() -> BTreeMap<String, NormPoint> {
    [
        ("transmute", NormPoint::new(0.044_670, 0.255_882)),
        ("alt", NormPoint::new(0.073_622, 0.258_824)),
        ("aug", NormPoint::new(0.103_402, 0.260_294)),
        ("regal", NormPoint::new(0.104_229, 0.310_294)),
        ("annulment", NormPoint::new(0.157_895, 0.310_777)),
        ("alch", NormPoint::new(0.228_311, 0.257_353)),
        ("scour", NormPoint::new(0.239_065, 0.373_529)),
        ("chaos", NormPoint::new(0.26, 0.258_824)),
        ("wisdom_scroll", NormPoint::new(0.07, 0.19)),
        ("exalted", NormPoint::new(0.188_910, 0.307_435)),
    ]
    .into_iter()
    .map(|(key, point)| (key.to_string(), point))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_cover_supported_currencies() {
        let defaults = currency_tab_supported_defaults();
        assert_eq!(defaults.len(), 10);
        for key in [
            "transmute",
            "alt",
            "aug",
            "regal",
            "alch",
            "scour",
            "chaos",
            "wisdom_scroll",
            "exalted",
            "annulment",
        ] {
            let point = defaults.get(key).unwrap();
            assert!(point.is_valid(), "{key} is not normalized: {point:?}");
        }
    }

    #[test]
    fn defaults_are_explicit_per_currency() {
        let defaults = currency_tab_supported_defaults();
        // Wisdom scroll sits outside the regular currency rows/columns.
        assert_eq!(defaults["wisdom_scroll"], NormPoint::new(0.07, 0.19));
        assert_eq!(defaults["transmute"], NormPoint::new(0.044_670, 0.255_882));
    }
}
