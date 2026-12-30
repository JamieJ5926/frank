use serde::Deserialize;

use crate::{BUILT_IN_FRAMES, Frames};

impl<'de> Deserialize<'de> for Frames {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FramesVisitor;

        impl<'de> serde::de::Visitor<'de> for FramesVisitor {
            type Value = Frames;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a list of frames, or the name of a built-in frame set")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Frames, E> {
                let Some((_, frames)) = BUILT_IN_FRAMES.iter().find(|(name, _)| *name == value)
                else {
                    let names: Vec<&str> = BUILT_IN_FRAMES.iter().map(|(name, _)| *name).collect();
                    return Err(E::custom(format!(
                        "unknown frame set {value:?}; the built-in sets are {}",
                        names.join(", ")
                    )));
                };
                Ok(Frames(
                    frames.iter().map(|frame| (*frame).to_owned()).collect(),
                ))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Frames, A::Error> {
                let mut frames = Vec::new();
                while let Some(frame) = seq.next_element::<String>()? {
                    frames.push(frame);
                }
                if frames.is_empty() {
                    return Err(serde::de::Error::custom(
                        "a frame list needs at least one frame",
                    ));
                }
                Ok(Frames(frames))
            }
        }

        deserializer.deserialize_any(FramesVisitor)
    }
}
