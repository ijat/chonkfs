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

/// `incompat` bit 0, `packed` (chonkfs 0.2.0): the image may hold kind-2
/// extent mappings, chunk and pack tables and compressed packs. An older
/// build can't read that data or keep its reference counts, so it must refuse.
pub const INCOMPAT_PACKED: u64 = 1 << 0;

/// `incompat` bit 1, `compressed-meta` (chonkfs 0.3.0): metadata blocks may
/// be stored compressed or transformed, and the page table is record kind 3,
/// which names each block's codec and transform. An older build would hand
/// the stored bytes to redb as pages, so it must refuse.
pub const INCOMPAT_COMPRESSED_META: u64 = 1 << 1;

/// `incompat` bit 2, `encrypted` (chonkfs 0.6.0): the header carries records 4
/// to 6 (encryption, key slots, keyed check) and everything the image stores
/// is sealed. An older build would take sealed bytes for damage, so it must
/// refuse. Requires `packed` and `compressed-meta`. Set only while an image is
/// created; no upgrade adds it.
pub const INCOMPAT_ENCRYPTED: u64 = 1 << 2;

/// `ro_compat` bit 0, `recovery` (chonkfs 0.4.0): packs may have an
/// `fs.recovery` row and a parity extent. An older build can read everything
/// else in the image, but would free and move packs without their rows, so it
/// may only read. Requires `packed`.
pub const RO_COMPAT_RECOVERY: u64 = 1 << 0;

/// What this build understands.
pub const KNOWN: FeatureSet = FeatureSet {
    compat: 0,
    ro_compat: RO_COMPAT_RECOVERY,
    incompat: INCOMPAT_PACKED | INCOMPAT_COMPRESSED_META | INCOMPAT_ENCRYPTED,
};

/// The bits a new image gets at any nonzero recovery percentage: `packed |
/// compressed-meta | recovery`. Existing images only gain them through an
/// explicit upgrade, never by being opened.
pub const CREATE_FEATURES: FeatureSet = FeatureSet {
    compat: 0,
    ro_compat: RO_COMPAT_RECOVERY,
    incompat: INCOMPAT_PACKED | INCOMPAT_COMPRESSED_META,
};

/// The bits an image at `recovery_percent` should have: [`CREATE_FEATURES`],
/// less `recovery` at 0 %. Such an image has nothing to protect, so the bit
/// would only cost it being writable by older builds.
pub fn create_features(recovery_percent: u8) -> FeatureSet {
    if recovery_percent == 0 {
        FeatureSet {
            ro_compat: CREATE_FEATURES.ro_compat & !RO_COMPAT_RECOVERY,
            ..CREATE_FEATURES
        }
    } else {
        CREATE_FEATURES
    }
}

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
    /// Whether every bit of `other` is also set here.
    pub fn contains(&self, other: &Self) -> bool {
        self.compat & other.compat == other.compat
            && self.ro_compat & other.ro_compat == other.ro_compat
            && self.incompat & other.incompat == other.incompat
    }

    /// The bits set in either set.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        Self {
            compat: self.compat | other.compat,
            ro_compat: self.ro_compat | other.ro_compat,
            incompat: self.incompat | other.incompat,
        }
    }

    /// The bits set here and not in `other`.
    #[must_use]
    pub fn difference(&self, other: &Self) -> Self {
        Self {
            compat: self.compat & !other.compat,
            ro_compat: self.ro_compat & !other.ro_compat,
            incompat: self.incompat & !other.incompat,
        }
    }

    /// Whether no bit is set.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Whether the `packed` feature is set: kind-2 mappings, `fs.chunk` and
    /// `fs.pack` may exist.
    pub fn is_packed(&self) -> bool {
        self.incompat & INCOMPAT_PACKED != 0
    }

    /// Whether the `compressed-meta` feature is set: metadata blocks may be
    /// stored compressed, and the page table may be record kind 3.
    pub fn has_compressed_meta(&self) -> bool {
        self.incompat & INCOMPAT_COMPRESSED_META != 0
    }

    /// Whether the `encrypted` feature is set: the image opens only with a key.
    pub fn is_encrypted(&self) -> bool {
        self.incompat & INCOMPAT_ENCRYPTED != 0
    }

    /// Whether the `recovery` feature is set: `fs.recovery` and parity extents
    /// may exist.
    pub fn has_recovery(&self) -> bool {
        self.ro_compat & RO_COMPAT_RECOVERY != 0
    }

    /// The set in words for `check` and `upgrade`: feature names, bits this
    /// build doesn't name as `<set> 0x…`, or `none`.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.incompat & INCOMPAT_PACKED != 0 {
            parts.push("packed".to_owned());
        }
        if self.has_compressed_meta() {
            parts.push("compressed-meta".to_owned());
        }
        if self.is_encrypted() {
            parts.push("encrypted".to_owned());
        }
        if self.has_recovery() {
            parts.push("recovery".to_owned());
        }
        for (set, bits, named) in [
            ("compat", self.compat, 0),
            ("ro_compat", self.ro_compat, KNOWN.ro_compat),
            ("incompat", self.incompat, KNOWN.incompat),
        ] {
            if bits & !named != 0 {
                parts.push(format!("{set} {:#x}", bits & !named));
            }
        }
        if parts.is_empty() {
            "none".to_owned()
        } else {
            parts.join(", ")
        }
    }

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
    fn feature_bits_are_pinned_forever() {
        assert_eq!(INCOMPAT_PACKED, 1);
        assert_eq!(INCOMPAT_COMPRESSED_META, 2);
        assert_eq!(RO_COMPAT_RECOVERY, 1);
        assert_eq!(INCOMPAT_ENCRYPTED, 4);
        assert_eq!(KNOWN.incompat, 7);
        assert_eq!((KNOWN.compat, KNOWN.ro_compat), (0, 1));
        // A plain create never makes an encrypted image.
        assert_eq!(
            CREATE_FEATURES.incompat,
            KNOWN.incompat & !INCOMPAT_ENCRYPTED
        );
        assert_eq!(
            (CREATE_FEATURES.compat, CREATE_FEATURES.ro_compat),
            (0, RO_COMPAT_RECOVERY)
        );
    }

    #[test]
    fn only_zero_percent_leaves_recovery_out() {
        let off = create_features(0);
        assert!(!off.has_recovery());
        assert_eq!(off.difference(&CREATE_FEATURES), FeatureSet::default());
        assert_eq!(
            CREATE_FEATURES.difference(&off),
            FeatureSet {
                ro_compat: RO_COMPAT_RECOVERY,
                ..FeatureSet::default()
            }
        );
        for percent in [1, 5, 50, u8::MAX] {
            assert_eq!(create_features(percent), CREATE_FEATURES);
        }
    }

    #[test]
    fn known_images_are_read_write_and_other_incompat_bits_are_refused() {
        for incompat in [
            INCOMPAT_PACKED,
            INCOMPAT_COMPRESSED_META,
            INCOMPAT_PACKED | INCOMPAT_COMPRESSED_META,
            KNOWN.incompat,
        ] {
            let image = FeatureSet {
                incompat,
                ..FeatureSet::default()
            };
            assert_eq!(image.access(&KNOWN), Access::ReadWrite);
        }
        // Every incompat bit but 0 to 2 is unknown to this build.
        for bit in 3..64 {
            let image = FeatureSet {
                incompat: INCOMPAT_PACKED | (1 << bit),
                ..FeatureSet::default()
            };
            assert_eq!(
                image.access(&KNOWN),
                Access::Refuse {
                    unknown_incompat: 1 << bit
                }
            );
        }
    }

    #[test]
    fn set_algebra() {
        let packed = FeatureSet {
            incompat: INCOMPAT_PACKED,
            ..FeatureSet::default()
        };
        let other = FeatureSet {
            compat: 1 << 2,
            ro_compat: 1 << 4,
            incompat: 1 << 9,
        };
        let both = packed.union(&other);
        assert!(both.contains(&packed) && both.contains(&other));
        assert!(!packed.contains(&other));
        assert!(packed.contains(&FeatureSet::default()));
        assert_eq!(both.difference(&packed), other);
        assert_eq!(both.difference(&both), FeatureSet::default());
        assert!(FeatureSet::default().is_empty() && !packed.is_empty());
        assert!(packed.is_packed() && both.is_packed());
        assert!(!other.is_packed() && !FeatureSet::default().is_packed());
        assert!(KNOWN.contains(&packed) && !KNOWN.contains(&other));
    }

    #[test]
    fn describe_names_known_bits_and_shows_unknown_ones() {
        assert_eq!(FeatureSet::default().describe(), "none");
        assert_eq!(
            CREATE_FEATURES.describe(),
            "packed, compressed-meta, recovery"
        );
        assert_eq!(create_features(0).describe(), "packed, compressed-meta");
        let odd = FeatureSet {
            compat: 1,
            ro_compat: 2,
            incompat: INCOMPAT_PACKED | 16,
        };
        assert_eq!(
            odd.describe(),
            "packed, compat 0x1, ro_compat 0x2, incompat 0x10"
        );
        let both = FeatureSet {
            incompat: INCOMPAT_PACKED | INCOMPAT_COMPRESSED_META | 8,
            ..FeatureSet::default()
        };
        assert_eq!(both.describe(), "packed, compressed-meta, incompat 0x8");
        assert_eq!(
            KNOWN.describe(),
            "packed, compressed-meta, encrypted, recovery"
        );
        assert!(KNOWN.is_encrypted() && !both.is_encrypted());
        assert!(both.has_compressed_meta() && !odd.has_compressed_meta());
        let recovery = FeatureSet {
            ro_compat: RO_COMPAT_RECOVERY | 4,
            incompat: INCOMPAT_PACKED,
            ..FeatureSet::default()
        };
        assert_eq!(recovery.describe(), "packed, recovery, ro_compat 0x4");
        assert!(recovery.has_recovery() && !odd.has_recovery());
    }

    #[test]
    fn the_recovery_bit_keeps_an_image_read_write_here_and_read_only_before_it() {
        let image = FeatureSet {
            ro_compat: RO_COMPAT_RECOVERY,
            incompat: INCOMPAT_PACKED | INCOMPAT_COMPRESSED_META,
            ..FeatureSet::default()
        };
        assert_eq!(image.access(&KNOWN), Access::ReadWrite);
        let older = FeatureSet {
            ro_compat: 0,
            ..KNOWN
        };
        assert_eq!(
            image.access(&older),
            Access::ReadOnly {
                unknown_ro_compat: RO_COMPAT_RECOVERY
            }
        );
    }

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
            ro_compat: 1 << 1,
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
