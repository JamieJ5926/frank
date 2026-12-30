use super::{
    ShapeDimensions, ShapeRenderOptions, ShapeRenderer,
    corners::corners,
    rectangle::{box_attachment_point, box_dimensions, render_box},
};
use crate::mermaid::{
    canvas::{Canvas, DrawingCoord},
    flowchart::{Dir, NodeShape},
};

/// Diamond-decorated decision node renderer.
pub struct Diamond;

impl ShapeRenderer for Diamond {
    fn dimensions(&self, label: &str, opts: &ShapeRenderOptions) -> ShapeDimensions {
        box_dimensions(label, opts)
    }

    fn render(&self, label: &str, dims: &ShapeDimensions, _opts: &ShapeRenderOptions) -> Canvas {
        render_box(label, dims, corners(NodeShape::Diamond))
    }

    fn attachment_point(
        &self,
        dir: Dir,
        dims: &ShapeDimensions,
        base: DrawingCoord,
    ) -> DrawingCoord {
        box_attachment_point(dir, dims, base)
    }
}
