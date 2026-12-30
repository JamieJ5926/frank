use super::super::NodeShape;

/// Four corner glyphs used to distinguish otherwise rectangular node shapes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CornerChars {
    /// Glyph at the upper-left corner.
    pub top_left: char,
    /// Glyph at the upper-right corner.
    pub top_right: char,
    /// Glyph at the lower-left corner.
    pub bottom_left: char,
    /// Glyph at the lower-right corner.
    pub bottom_right: char,
}

impl CornerChars {
    const fn new(top_left: char, top_right: char, bottom_left: char, bottom_right: char) -> Self {
        Self {
            top_left,
            top_right,
            bottom_left,
            bottom_right,
        }
    }
}

/// Return the corner glyphs for a node shape.
pub const fn corners(shape: NodeShape) -> CornerChars {
    match shape {
        NodeShape::Rectangle => CornerChars::new('┌', '┐', '└', '┘'),
        NodeShape::Rounded => CornerChars::new('╭', '╮', '╰', '╯'),
        NodeShape::Circle => CornerChars::new('◯', '◯', '◯', '◯'),
        NodeShape::DoubleCircle => CornerChars::new('◎', '◎', '◎', '◎'),
        NodeShape::Diamond => CornerChars::new('◇', '◇', '◇', '◇'),
        NodeShape::Hexagon => CornerChars::new('⌜', '⌝', '⌞', '⌟'),
        NodeShape::Stadium => CornerChars::new('(', ')', '(', ')'),
        NodeShape::Subroutine => CornerChars::new('╟', '╢', '╟', '╢'),
        NodeShape::Cylinder => CornerChars::new('╭', '╮', '╰', '╯'),
        NodeShape::Asymmetric => CornerChars::new('▷', '┐', '▷', '┘'),
        NodeShape::Trapezoid => CornerChars::new('/', '\\', '└', '┘'),
        NodeShape::TrapezoidAlt => CornerChars::new('┌', '┐', '\\', '/'),
        NodeShape::StateStart => CornerChars::new('●', '●', '●', '●'),
        NodeShape::StateEnd => CornerChars::new('◉', '◉', '◉', '◉'),
    }
}
