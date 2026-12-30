use serde::Deserialize;

/// An animation colour from a theme file: a 256-colour palette index, or `"default"` for the
/// terminal's own foreground. A theme that must not impose a colour names `"default"`, and the
/// effect then falls back to bold.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FxColour {
    Index(u8),
    #[default]
    Default,
}

impl FxColour {
    /// The palette index, or `None` when the theme names the terminal's own colour.
    pub fn index(self) -> Option<u8> {
        match self {
            Self::Index(index) => Some(index),
            Self::Default => None,
        }
    }
}

impl<'de> Deserialize<'de> for FxColour {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ColourVisitor;

        impl serde::de::Visitor<'_> for ColourVisitor {
            type Value = FxColour;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a 256-colour palette index, or \"default\"")
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<FxColour, E> {
                u8::try_from(value)
                    .map(FxColour::Index)
                    .map_err(|_| E::custom("a palette index is 0 to 255"))
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<FxColour, E> {
                u64::try_from(value)
                    .map_err(|_| E::custom("a palette index is 0 to 255"))
                    .and_then(|value| self.visit_u64(value))
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<FxColour, E> {
                if value == "default" {
                    Ok(FxColour::Default)
                } else {
                    Err(E::custom(format!(
                        "expected a palette index or \"default\", found {value:?}"
                    )))
                }
            }
        }

        deserializer.deserialize_any(ColourVisitor)
    }
}
