//! ext4-style feature bitsets (DECISIONS.md → Versioning & upgrades).
//!
//! Instead of one version number, an image advertises what it uses in three
//! bitsets. A reader compares them against what it knows to decide whether it
//! may write, may only read, or must refuse. Bits are assigned once and never
//! reused; FORMAT.md lists every one.

/// Feature bits recorded in an image header.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeatureSet {
    /// Features an older reader can ignore and still read and write.
    pub compat: u64,
    /// Features an older reader can ignore only when mounting read-only.
    pub ro_compat: u64,
    /// Features an older reader must refuse.
    pub incompat: u64,
}

/// What this build understands. Format v1 defines no bits yet.
pub const KNOWN: FeatureSet = FeatureSet {
    compat: 0,
    ro_compat: 0,
    incompat: 0,
};

/// How a reader may use an image, given its feature bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Every feature is understood.
    ReadWrite,
    /// Unknown `ro_compat` bits are set: reading is safe, writing is not.
    ReadOnly {
        /// The `ro_compat` bits this build doesn't know.
        unknown_ro_compat: u64,
    },
    /// Unknown `incompat` bits are set: this build must not open the image.
    Refuse {
        /// The `incompat` bits this build doesn't know.
        unknown_incompat: u64,
    },
}

impl FeatureSet {
    /// Decides how this build (which knows `known`) may use an image with
    /// these bits. Unknown `compat` bits never restrict access.
    pub fn access(&self, known: &FeatureSet) -> Access {
        let unknown_incompat = self.incompat & !known.incompat;
        if unknown_incompat != 0 {
            return Access::Refuse { unknown_incompat };
        }
        let unknown_ro_compat = self.ro_compat & !known.ro_compat;
        if unknown_ro_compat != 0 {
            return Access::ReadOnly { unknown_ro_compat };
        }
        Access::ReadWrite
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_compat_bits_are_ignored() {
        let image = FeatureSet {
            compat: 1 << 5,
            ..FeatureSet::default()
        };
        assert_eq!(image.access(&KNOWN), Access::ReadWrite);
    }

    #[test]
    fn unknown_ro_compat_bits_force_read_only() {
        let image = FeatureSet {
            ro_compat: 1 << 3,
            ..FeatureSet::default()
        };
        assert_eq!(
            image.access(&KNOWN),
            Access::ReadOnly {
                unknown_ro_compat: 1 << 3
            }
        );
    }

    #[test]
    fn unknown_incompat_bits_win_over_ro_compat() {
        let image = FeatureSet {
            compat: 0,
            ro_compat: 1,
            incompat: 1 << 63,
        };
        assert_eq!(
            image.access(&KNOWN),
            Access::Refuse {
                unknown_incompat: 1 << 63
            }
        );
    }
}
