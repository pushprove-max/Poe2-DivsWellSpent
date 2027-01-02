//! Local item artwork. An item shows a permitted image only when a verified mapping matches its patch,
//! its identity and its variant. Any other item shows a neutral outline labelled "Image unavailable".

use crate::domain::{Item, Rarity};

/// The label of the neutral outline that stands in for missing artwork.
pub const IMAGE_UNAVAILABLE: &str = "Image unavailable";

/// A verified local mapping from one item to one permitted image. `variant` is `None` for the base artwork.
#[derive(Debug)]
pub struct Mapping {
    pub patch: String,
    pub rarity: Rarity,
    /// The rare or unique name; `None` for normal and magic items.
    pub name: Option<String>,
    pub base: String,
    pub variant: Option<String>,
    pub source: String,
    /// The credit the image must show. A blank credit means the mapping has none, so it is never shown.
    pub attribution: String,
    /// The image's version. A blank version means the mapping has none, so it is never shown.
    pub version: String,
    /// `false` when the mapping's rights do not allow the image to be shown.
    pub permitted: bool,
    /// Unix seconds. The mapping is expired at this time and after it.
    pub expires: u64,
    /// The image's supplied size, which keeps its proportions.
    pub width: u32,
    pub height: u32,
}

/// What an item slot shows: a permitted image with its layout, or the neutral outline.
#[derive(Debug, PartialEq, Eq)]
pub enum Artwork<'a> {
    Image { source: &'a str, width: u32, height: u32 },
    Outline { label: &'static str },
}

/// Picks the artwork for one item of `patch`. The exact variant mapping wins over the base mapping. A
/// chosen mapping that is disallowed, expired, or has no attribution or version gives the outline; it never falls
/// back to another mapping.
pub fn resolve<'a>(
    patch: &str,
    item: &Item,
    variant: Option<&str>,
    mappings: &'a [Mapping],
    now: u64,
) -> Artwork<'a> {
    let matching: Vec<&Mapping> = mappings
        .iter()
        .filter(|mapping| {
            mapping.patch == patch
                && mapping.rarity == item.rarity
                && mapping.name == item.name
                && mapping.base == item.base
        })
        .collect();
    let exact = variant.and_then(|variant| {
        matching
            .iter()
            .copied()
            .find(|mapping| mapping.variant.as_deref() == Some(variant))
    });
    let chosen = exact.or_else(|| matching.iter().copied().find(|mapping| mapping.variant.is_none()));
    match chosen {
        Some(mapping)
            if mapping.permitted
                && now < mapping.expires
                && !mapping.attribution.trim().is_empty()
                && !mapping.version.trim().is_empty() =>
        {
            Artwork::Image {
                source: &mapping.source,
                width: mapping.width,
                height: mapping.height,
            }
        }
        _ => Artwork::Outline { label: IMAGE_UNAVAILABLE },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const PATCH: &str = "example-patch";
    const NOW: u64 = 1_800_000_000;

    fn item(rarity: Rarity, name: Option<&str>, base: &str) -> Item {
        Item {
            instance: "example-item-1".to_string(),
            rarity,
            name: name.map(str::to_string),
            base: base.to_string(),
            variants: Vec::new(),
            raw_mods: Vec::new(),
            quality: 0,
            corrupted: false,
            requirements: BTreeMap::new(),
            augments: Vec::new(),
            sockets: Vec::new(),
            art: None,
        }
    }

    /// A permitted mapping for `item`'s identity, valid for an hour after `NOW`.
    fn mapping(item: &Item, variant: Option<&str>, source: &str, width: u32, height: u32) -> Mapping {
        Mapping {
            patch: PATCH.to_string(),
            rarity: item.rarity,
            name: item.name.clone(),
            base: item.base.clone(),
            variant: variant.map(str::to_string),
            source: source.to_string(),
            attribution: "Example artist".to_string(),
            version: "1".to_string(),
            permitted: true,
            expires: NOW + 3_600,
            width,
            height,
        }
    }

    fn outline() -> Artwork<'static> {
        Artwork::Outline { label: IMAGE_UNAVAILABLE }
    }

    // Catches a base mapping picked over the exact variant, or a variant shown with the base's size.
    #[test]
    fn local_variant_wins_over_base_artwork() {
        let helmet = item(Rarity::Rare, None, "Example Helmet");
        let mappings = [
            mapping(&helmet, None, "base.png", 100, 50),
            mapping(&helmet, Some("Tier 2"), "tier-2.png", 64, 48),
        ];
        assert_eq!(
            resolve(PATCH, &helmet, Some("Tier 2"), &mappings, NOW),
            Artwork::Image { source: "tier-2.png", width: 64, height: 48 }
        );
    }

    // Catches an unmapped variant shown with no art, and a variant-only mapping shown for the base item.
    #[test]
    fn base_artwork_is_used_when_the_variant_has_no_mapping() {
        let helmet = item(Rarity::Rare, None, "Example Helmet");
        let base = [mapping(&helmet, None, "base.png", 100, 50)];
        assert_eq!(
            resolve(PATCH, &helmet, Some("Tier 9"), &base, NOW),
            Artwork::Image { source: "base.png", width: 100, height: 50 }
        );
        let variant_only = [mapping(&helmet, Some("Tier 2"), "tier-2.png", 64, 48)];
        assert_eq!(resolve(PATCH, &helmet, None, &variant_only, NOW), outline());
    }

    // Catches a mapping matched without its patch, and one matched to an item with another base.
    #[test]
    fn wrong_patch_or_unknown_identity_shows_the_outline() {
        let helmet = item(Rarity::Rare, None, "Example Helmet");
        let mappings = [mapping(&helmet, None, "base.png", 100, 50)];
        assert_eq!(resolve("other-patch", &helmet, None, &mappings, NOW), outline());
        let boots = item(Rarity::Rare, None, "Example Boots");
        assert_eq!(resolve(PATCH, &boots, None, &mappings, NOW), outline());
    }

    // Catches an expiry read one second late, and an expired or disallowed variant that falls back to base art.
    #[test]
    fn expired_or_disallowed_mapping_shows_the_outline_without_falling_back() {
        let helmet = item(Rarity::Rare, None, "Example Helmet");
        let mut expired = mapping(&helmet, Some("Tier 2"), "tier-2.png", 64, 48);
        expired.expires = NOW;
        let base = mapping(&helmet, None, "base.png", 100, 50);
        assert_eq!(resolve(PATCH, &helmet, Some("Tier 2"), &[expired, base], NOW), outline());

        let mut last_second = mapping(&helmet, None, "base.png", 100, 50);
        last_second.expires = NOW + 1;
        assert_eq!(
            resolve(PATCH, &helmet, None, std::slice::from_ref(&last_second), NOW),
            Artwork::Image { source: "base.png", width: 100, height: 50 }
        );

        let mut disallowed = mapping(&helmet, None, "base.png", 100, 50);
        disallowed.permitted = false;
        assert_eq!(resolve(PATCH, &helmet, None, &[disallowed], NOW), outline());
    }

    // Catches a mapping matched on the display name alone, so a rare item named like a unique gets unique art.
    #[test]
    fn rare_name_cannot_select_unique_art() {
        let unique = item(Rarity::Unique, Some("Example Unique"), "Example Helmet");
        let rare = item(Rarity::Rare, Some("Example Unique"), "Example Helmet");
        let mappings = [mapping(&unique, None, "unique.png", 100, 50)];
        assert_eq!(resolve(PATCH, &rare, None, &mappings, NOW), outline());
        assert_eq!(
            resolve(PATCH, &unique, None, &mappings, NOW),
            Artwork::Image { source: "unique.png", width: 100, height: 50 }
        );
    }

    // Catches a permitted mapping with no credit or version, which would show art without the metadata it must carry.
    #[test]
    fn mapping_without_attribution_or_version_shows_the_outline() {
        let helmet = item(Rarity::Rare, None, "Example Helmet");
        let mut uncredited = mapping(&helmet, None, "base.png", 100, 50);
        uncredited.attribution = " ".to_string();
        assert_eq!(resolve(PATCH, &helmet, None, std::slice::from_ref(&uncredited), NOW), outline());
        let mut unversioned = mapping(&helmet, None, "base.png", 100, 50);
        unversioned.version = String::new();
        assert_eq!(resolve(PATCH, &helmet, None, &[unversioned], NOW), outline());
    }
}
