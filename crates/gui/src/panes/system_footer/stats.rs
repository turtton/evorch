//! Ratios and sizes for the footer's CPU, memory and disk bars. The readings themselves are
//! the core's: the footer only draws what [`workbench_protocol::namespaces::diagnostics::SystemStats`]
//! carried to it.

use workbench_protocol::namespaces::diagnostics::{ByteUsage, MAX_CPU_BASIS_POINTS};

/// A used amount out of a total, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub used: u64,
    pub total: u64,
}

impl Usage {
    /// The used share in `0.0..=1.0`; an empty total reads as unused.
    #[must_use]
    pub fn ratio(self) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        #[allow(clippy::cast_precision_loss)]
        let ratio = self.used as f64 / self.total as f64;
        ratio.clamp(0.0, 1.0)
    }
}

impl From<ByteUsage> for Usage {
    fn from(usage: ByteUsage) -> Self {
        Self {
            used: usage.used_bytes,
            total: usage.total_bytes,
        }
    }
}

/// The CPU load as a share in `0.0..=1.0`, from hundredths of a percent.
#[must_use]
pub fn cpu_ratio(basis_points: u16) -> f64 {
    (f64::from(basis_points) / f64::from(MAX_CPU_BASIS_POINTS)).clamp(0.0, 1.0)
}

/// Binary-unit size, such as `7.8 GiB`.
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    #[allow(clippy::cast_precision_loss)]
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(used: u64, total: u64) -> Usage {
        Usage { used, total }
    }

    // Given: usages that are empty, partial, full and over-full
    // When: the ratio is taken / Then: it stays inside 0..=1 and an empty total reads as unused
    #[test]
    fn usage_ratio_is_clamped_and_total_free() {
        assert!(usage(5, 0).ratio().abs() < f64::EPSILON);
        assert!((usage(1, 4).ratio() - 0.25).abs() < f64::EPSILON);
        assert!((usage(4, 4).ratio() - 1.0).abs() < f64::EPSILON);
        assert!((usage(9, 4).ratio() - 1.0).abs() < f64::EPSILON);
    }

    // Given: CPU loads in hundredths of a percent / When: converted / Then: a share in 0..=1
    #[test]
    fn cpu_ratio_follows_basis_points_and_clamps() {
        assert!(cpu_ratio(0).abs() < f64::EPSILON);
        assert!((cpu_ratio(3750) - 0.375).abs() < 1e-9);
        assert!((cpu_ratio(10_000) - 1.0).abs() < f64::EPSILON);
        assert!((cpu_ratio(u16::MAX) - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn sizes_use_binary_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024 * 1024 / 2), "2.5 GiB");
        assert_eq!(format_bytes(3 * 1024_u64.pow(4)), "3.0 TiB");
        assert_eq!(format_bytes(2048 * 1024_u64.pow(4)), "2048.0 TiB");
    }
}
