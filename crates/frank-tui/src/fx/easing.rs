//! The easing curves a preset names, as camelCase strings.

use std::str::FromStr;

use tachyonfx::Interpolation;

use super::UnknownName;

/// An easing curve: a tachyonfx [`Interpolation`] under its camelCase name.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Easing(pub(super) Interpolation);

const EASING_NAMES: [(Interpolation, &str); 33] = [
    (Interpolation::Linear, "linear"),
    (Interpolation::SineIn, "sineIn"),
    (Interpolation::SineOut, "sineOut"),
    (Interpolation::SineInOut, "sineInOut"),
    (Interpolation::QuadIn, "quadIn"),
    (Interpolation::QuadOut, "quadOut"),
    (Interpolation::QuadInOut, "quadInOut"),
    (Interpolation::CubicIn, "cubicIn"),
    (Interpolation::CubicOut, "cubicOut"),
    (Interpolation::CubicInOut, "cubicInOut"),
    (Interpolation::QuartIn, "quartIn"),
    (Interpolation::QuartOut, "quartOut"),
    (Interpolation::QuartInOut, "quartInOut"),
    (Interpolation::QuintIn, "quintIn"),
    (Interpolation::QuintOut, "quintOut"),
    (Interpolation::QuintInOut, "quintInOut"),
    (Interpolation::ExpoIn, "expoIn"),
    (Interpolation::ExpoOut, "expoOut"),
    (Interpolation::ExpoInOut, "expoInOut"),
    (Interpolation::CircIn, "circIn"),
    (Interpolation::CircOut, "circOut"),
    (Interpolation::CircInOut, "circInOut"),
    (Interpolation::BackIn, "backIn"),
    (Interpolation::BackOut, "backOut"),
    (Interpolation::BackInOut, "backInOut"),
    (Interpolation::BounceIn, "bounceIn"),
    (Interpolation::BounceOut, "bounceOut"),
    (Interpolation::BounceInOut, "bounceInOut"),
    (Interpolation::ElasticIn, "elasticIn"),
    (Interpolation::ElasticOut, "elasticOut"),
    (Interpolation::ElasticInOut, "elasticInOut"),
    (Interpolation::SmoothStep, "smoothStep"),
    (Interpolation::Spring, "spring"),
];

impl FromStr for Easing {
    type Err = UnknownName;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        EASING_NAMES
            .iter()
            .find(|(_, name)| *name == s)
            .map(|(curve, _)| Self(*curve))
            .ok_or_else(|| UnknownName(s.to_owned()))
    }
}
