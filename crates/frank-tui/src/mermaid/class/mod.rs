pub mod parser;

use std::collections::HashMap;

pub use parser::parse_class_diagram;

use crate::mermaid::{
    canvas::{Canvas, Cell, to_cells},
    flowchart::draw::{multi_box_size, set_cell, stamp_multi_box},
    text::{display_width, split_lines},
};

/// Parsed logical structure of a Mermaid class diagram.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClassDiagram {
    /// Classes in first-declaration order.
    pub classes: Vec<ClassNode>,
    /// Relationships in source order.
    pub relationships: Vec<ClassRelationship>,
    /// Namespace groups in closing-brace order.
    pub namespaces: Vec<ClassNamespace>,
}

/// One class declaration and its UML compartments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassNode {
    /// Mermaid identifier used by relationships.
    pub id: String,
    /// Display name, including normalized generic notation.
    pub label: String,
    /// UML annotation without surrounding angle brackets.
    pub annotation: Option<String>,
    /// Field and property members.
    pub attributes: Vec<ClassMember>,
    /// Function members.
    pub methods: Vec<ClassMember>,
}

/// Visibility classifier on a class member.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Visibility {
    /// No explicit visibility marker.
    #[default]
    None,
    /// Public (`+`).
    Public,
    /// Private (`-`).
    Private,
    /// Protected (`#`).
    Protected,
    /// Package (`~`).
    Package,
}

impl Visibility {
    const fn marker(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Public => "+",
            Self::Private => "-",
            Self::Protected => "#",
            Self::Package => "~",
        }
    }
}

/// Attribute or method parsed from a class body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassMember {
    /// UML visibility.
    pub visibility: Visibility,
    /// Member name without a trailing classifier.
    pub name: String,
    /// Optional declared type.
    pub type_name: Option<String>,
    /// Whether the member has the Mermaid static (`$`) classifier.
    pub is_static: bool,
    /// Whether the member has the Mermaid abstract (`*`) classifier.
    pub is_abstract: bool,
    /// Whether the source member used method parentheses.
    pub is_method: bool,
    /// Raw method parameter text, when non-empty.
    pub params: Option<String>,
}

/// UML relationship line style and endpoint marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationshipType {
    /// Solid line with a hollow triangle.
    Inheritance,
    /// Solid line with a filled diamond.
    Composition,
    /// Solid line with a hollow diamond.
    Aggregation,
    /// Solid line with an open arrow.
    Association,
    /// Dashed line with an open arrow.
    Dependency,
    /// Dashed line with a hollow triangle.
    Realization,
}

/// Endpoint carrying a relationship's UML marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkerAt {
    /// Marker beside the relationship's `from` class.
    From,
    /// Marker beside the relationship's `to` class.
    To,
}

/// Relationship between two class identifiers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassRelationship {
    /// Source identifier as written.
    pub from: String,
    /// Target identifier as written.
    pub to: String,
    /// UML relationship kind.
    pub relationship_type: RelationshipType,
    /// Endpoint carrying the marker.
    pub marker_at: MarkerAt,
    /// Optional relationship label.
    pub label: Option<String>,
    /// Optional cardinality beside `from`.
    pub from_cardinality: Option<String>,
    /// Optional cardinality beside `to`.
    pub to_cardinality: Option<String>,
}

/// Namespace declaration and the explicitly declared classes it contains.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassNamespace {
    /// Namespace name.
    pub name: String,
    /// Class identifiers declared while the namespace was open.
    pub class_ids: Vec<String>,
}

fn format_member(member: &ClassMember) -> String {
    let type_suffix = member
        .type_name
        .as_ref()
        .map_or_default(|kind| format!(": {kind}"));
    format!(
        "{}{}{}",
        member.visibility.marker(),
        member.name,
        type_suffix
    )
}

fn build_class_sections(class: &ClassNode) -> Vec<Vec<String>> {
    let mut header = Vec::new();
    if let Some(annotation) = &class.annotation {
        header.push(format!("<<{annotation}>>"));
    }
    header.extend(split_lines(&class.label).map(str::to_owned));
    let attributes: Vec<String> = class.attributes.iter().map(format_member).collect();
    let methods: Vec<String> = class.methods.iter().map(format_member).collect();
    if attributes.is_empty() && methods.is_empty() {
        vec![header]
    } else if methods.is_empty() {
        vec![header, attributes]
    } else {
        vec![header, attributes, methods]
    }
}

#[derive(Clone, Copy)]
enum MarkerDirection {
    Up,
    Down,
}

const fn marker_shape(kind: RelationshipType, direction: MarkerDirection) -> char {
    match kind {
        RelationshipType::Inheritance | RelationshipType::Realization => match direction {
            MarkerDirection::Down => '△',
            MarkerDirection::Up => '▽',
        },
        RelationshipType::Composition => '◆',
        RelationshipType::Aggregation => '◇',
        RelationshipType::Association | RelationshipType::Dependency => match direction {
            MarkerDirection::Down => '▼',
            MarkerDirection::Up => '▲',
        },
    }
}

const fn is_dashed(kind: RelationshipType) -> bool {
    matches!(
        kind,
        RelationshipType::Dependency | RelationshipType::Realization
    )
}

struct PlacedClass {
    class_index: usize,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

fn set_char(canvas: &mut Canvas, x: i32, y: i32, character: char) {
    set_cell(canvas, x, y, Cell::from(character));
}

fn increase_size(canvas: &mut Canvas, x: i32, y: i32) {
    canvas.ensure_size(x + 1, y + 1);
}

fn inside_box(placed: &[Option<PlacedClass>], x: i32, y: i32, excluded: [usize; 2]) -> bool {
    placed.iter().flatten().any(|class| {
        !excluded.contains(&class.class_index)
            && x >= class.x
            && x < class.x + class.width
            && y >= class.y
            && y < class.y + class.height
    })
}

fn clear_column(
    placed: &[Option<PlacedClass>],
    start_x: i32,
    y1: i32,
    y2: i32,
    excluded: [usize; 2],
    total_width: i32,
) -> i32 {
    let clear = |x| (y1.min(y2)..=y1.max(y2)).all(|y| !inside_box(placed, x, y, excluded));
    if clear(start_x) {
        return start_x;
    }
    for offset in 1..total_width + 10 {
        let right_x = start_x + offset;
        if clear(right_x) {
            return right_x;
        }
        let left_x = start_x - offset;
        if left_x >= 0 && clear(left_x) {
            return left_x;
        }
    }
    total_width + 2
}

/// Render Mermaid class-diagram source as byte-compatible Unicode
/// text.
pub fn render(text: &str) -> String {
    let diagram = parse_class_diagram(text);
    if diagram.classes.is_empty() {
        return String::new();
    }

    let class_sections: Vec<Vec<Vec<String>>> =
        diagram.classes.iter().map(build_class_sections).collect();
    let class_sizes: Vec<(i32, i32)> = class_sections
        .iter()
        .map(|sections| multi_box_size(sections))
        .collect();

    let class_indices: HashMap<&str, usize> = diagram
        .classes
        .iter()
        .enumerate()
        .map(|(index, class)| (class.id.as_str(), index))
        .collect();
    let placed = place_classes(&diagram, &class_indices, &class_sizes);
    let (mut canvas, total_width, total_height) = paint_skeleton(&class_sections, &placed);
    for relationship in &diagram.relationships {
        draw_relationship(
            &mut canvas,
            relationship,
            &class_indices,
            &placed,
            total_width,
            total_height,
        );
    }
    canvas.render()
}

/// Places every class on its inheritance level, row by row, and returns the placement by class index.
fn place_classes(
    diagram: &ClassDiagram,
    class_indices: &HashMap<&str, usize>,
    class_sizes: &[(i32, i32)],
) -> Vec<Option<PlacedClass>> {
    let horizontal_gap = 4;
    let vertical_gap = 3;
    let mut parents = vec![Vec::<usize>::new(); diagram.classes.len()];
    let mut children = vec![Vec::<usize>::new(); diagram.classes.len()];
    for relationship in &diagram.relationships {
        let Some(&from) = class_indices.get(relationship.from.as_str()) else {
            continue;
        };
        let Some(&to) = class_indices.get(relationship.to.as_str()) else {
            continue;
        };
        let hierarchical = matches!(
            relationship.relationship_type,
            RelationshipType::Inheritance | RelationshipType::Realization
        );
        let (parent, child) = if hierarchical && relationship.marker_at == MarkerAt::To {
            (to, from)
        } else {
            (from, to)
        };
        if !parents[child].contains(&parent) {
            parents[child].push(parent);
        }
        if !children[parent].contains(&child) {
            children[parent].push(child);
        }
    }

    let mut levels = vec![None::<i32>; diagram.classes.len()];
    let mut queue = Vec::new();
    for (index, class_parents) in parents.iter().enumerate() {
        if class_parents.is_empty() {
            levels[index] = Some(0);
            queue.push(index);
        }
    }
    let level_cap = diagram.classes.len() as i32 - 1;
    let mut queue_index = 0;
    while queue_index < queue.len() {
        let parent = queue[queue_index];
        queue_index += 1;
        for &child in &children[parent] {
            let new_level = levels[parent].unwrap_or(0) + 1;
            if new_level > level_cap {
                continue;
            }
            if levels[child].is_none_or(|old_level| old_level < new_level) {
                levels[child] = Some(new_level);
                queue.push(child);
            }
        }
    }
    for level in &mut levels {
        if level.is_none() {
            *level = Some(0);
        }
    }
    let max_level = levels.iter().filter_map(|level| *level).max().unwrap_or(0);
    let mut level_groups = vec![Vec::<usize>::new(); max_level as usize + 1];
    for (index, level) in levels.iter().enumerate() {
        level_groups[level.unwrap_or(0) as usize].push(index);
    }

    let mut placed: Vec<Option<PlacedClass>> = (0..diagram.classes.len()).map(|_| None).collect();
    let mut current_y = 0;
    for group in level_groups {
        if group.is_empty() {
            continue;
        }
        let mut current_x = 0;
        let mut max_height = 0;
        for class_index in group {
            let (width, height) = class_sizes[class_index];
            placed[class_index] = Some(PlacedClass {
                class_index,
                x: current_x,
                y: current_y,
                width,
                height,
            });
            current_x += width + horizontal_gap;
            max_height = max_height.max(height);
        }
        current_y += max_height + vertical_gap;
    }

    placed
}

/// Sizes the canvas to the placed classes and stamps every class box on it.
fn paint_skeleton(
    class_sections: &[Vec<Vec<String>>],
    placed: &[Option<PlacedClass>],
) -> (Canvas, i32, i32) {
    let mut total_width = 0;
    let mut total_height = 0;
    for class in placed.iter().flatten() {
        total_width = total_width.max(class.x + class.width);
        total_height = total_height.max(class.y + class.height);
    }
    total_width += 4;
    total_height += 2;
    let mut canvas = Canvas::new(total_width, total_height);

    for class in placed.iter().flatten() {
        stamp_multi_box(
            &mut canvas,
            &class_sections[class.class_index],
            class.x,
            class.y,
        );
    }

    (canvas, total_width, total_height)
}

/// Routes one relationship's line and marker, then its label, around the placed classes.
fn draw_relationship(
    canvas: &mut Canvas,
    relationship: &ClassRelationship,
    class_indices: &HashMap<&str, usize>,
    placed: &[Option<PlacedClass>],
    total_width: i32,
    total_height: i32,
) {
    let Some(&from_index) = class_indices.get(relationship.from.as_str()) else {
        return;
    };
    let Some(&to_index) = class_indices.get(relationship.to.as_str()) else {
        return;
    };
    let Some(from) = &placed[from_index] else {
        return;
    };
    let Some(to) = &placed[to_index] else {
        return;
    };
    let line_horizontal = if is_dashed(relationship.relationship_type) {
        '╌'
    } else {
        '─'
    };
    let line_vertical = if is_dashed(relationship.relationship_type) {
        '┊'
    } else {
        '│'
    };
    let excluded = [from_index, to_index];
    let from_center_x = from.x + from.width / 2;
    let from_bottom_y = from.y + from.height - 1;
    let to_center_x = to.x + to.width / 2;
    let to_top_y = to.y;

    if from_bottom_y < to_top_y {
        route_down(
            canvas,
            relationship,
            placed,
            excluded,
            total_width,
            total_height,
            line_horizontal,
            line_vertical,
            from_center_x,
            from_bottom_y,
            to_center_x,
            to_top_y,
        );
    } else if to.y + to.height - 1 < from.y {
        route_up(
            canvas,
            relationship,
            from,
            to,
            from_center_x,
            to_center_x,
            total_height,
            line_horizontal,
            line_vertical,
        );
    } else {
        route_detour(
            canvas,
            relationship,
            to,
            from_center_x,
            to_center_x,
            from_bottom_y,
            total_width,
            line_horizontal,
            line_vertical,
        );
    }
    if let Some(label) = &relationship.label {
        draw_label(
            canvas,
            label,
            placed,
            excluded,
            from,
            to,
            from_bottom_y,
            to_top_y,
            from_center_x,
            to_center_x,
        );
    }
}

/// A relationship whose target sits below its source: down from the source, across, and into the target's top.
fn route_down(
    mut canvas: &mut Canvas,
    relationship: &ClassRelationship,
    placed: &[Option<PlacedClass>],
    excluded: [usize; 2],
    total_width: i32,
    total_height: i32,
    line_horizontal: char,
    line_vertical: char,
    from_center_x: i32,
    from_bottom_y: i32,
    to_center_x: i32,
    to_top_y: i32,
) {
    let route_x = clear_column(
        &placed,
        from_center_x,
        from_bottom_y + 1,
        to_top_y - 1,
        excluded,
        total_width,
    );
    let needs_detour = route_x != from_center_x;
    if route_x >= total_width {
        increase_size(&mut canvas, route_x + 2, total_height);
    }
    if needs_detour {
        route_down_detour(
            canvas,
            relationship,
            route_x,
            from_center_x,
            to_center_x,
            from_bottom_y,
            to_top_y,
            line_horizontal,
            line_vertical,
        );
    } else {
        route_down_direct(
            canvas,
            relationship,
            from_center_x,
            to_center_x,
            from_bottom_y,
            to_top_y,
            line_horizontal,
            line_vertical,
        );
    }
    if relationship.marker_at == MarkerAt::From {
        let marker = marker_shape(relationship.relationship_type, MarkerDirection::Down);
        set_char(&mut canvas, from_center_x, from_bottom_y + 1, marker);
    }
}

/// The detour arm of `route_down`: the line leaves the source through a column clear of boxes.
fn route_down_detour(
    mut canvas: &mut Canvas,
    relationship: &ClassRelationship,
    route_x: i32,
    from_center_x: i32,
    to_center_x: i32,
    from_bottom_y: i32,
    to_top_y: i32,
    line_horizontal: char,
    line_vertical: char,
) {
    let exit_y = from_bottom_y + 1;
    let entry_y = to_top_y - 1;
    for x in from_center_x.min(route_x)..=from_center_x.max(route_x) {
        set_char(&mut canvas, x, exit_y, line_horizontal);
    }
    if exit_y < canvas.height() {
        if from_center_x < route_x {
            set_char(&mut canvas, from_center_x, exit_y, '└');
            set_char(&mut canvas, route_x, exit_y, '┐');
        } else {
            set_char(&mut canvas, from_center_x, exit_y, '┘');
            set_char(&mut canvas, route_x, exit_y, '┌');
        }
    }
    for y in exit_y + 1..=entry_y {
        set_char(&mut canvas, route_x, y, line_vertical);
    }
    if route_x != to_center_x {
        for x in route_x.min(to_center_x)..=route_x.max(to_center_x) {
            set_char(&mut canvas, x, entry_y, line_horizontal);
        }
        if entry_y < canvas.height() {
            if route_x < to_center_x {
                set_char(&mut canvas, route_x, entry_y, '└');
                set_char(&mut canvas, to_center_x, entry_y, '┐');
            } else {
                set_char(&mut canvas, route_x, entry_y, '┘');
                set_char(&mut canvas, to_center_x, entry_y, '┌');
            }
        }
    }
    if relationship.marker_at == MarkerAt::To {
        let marker = marker_shape(relationship.relationship_type, MarkerDirection::Down);
        set_char(&mut canvas, to_center_x, entry_y, marker);
    }
}

/// The direct arm of `route_down`: a straight vertical run, with a jog at the middle when the centres differ.
fn route_down_direct(
    mut canvas: &mut Canvas,
    relationship: &ClassRelationship,
    from_center_x: i32,
    to_center_x: i32,
    from_bottom_y: i32,
    to_top_y: i32,
    line_horizontal: char,
    line_vertical: char,
) {
    let middle_y = from_bottom_y + (to_top_y - from_bottom_y) / 2;
    for y in from_bottom_y + 1..=middle_y {
        set_char(&mut canvas, from_center_x, y, line_vertical);
    }
    if from_center_x != to_center_x && middle_y < canvas.height() {
        for x in from_center_x.min(to_center_x)..=from_center_x.max(to_center_x) {
            set_char(&mut canvas, x, middle_y, line_horizontal);
        }
        let (from_corner, to_corner) = if from_center_x < to_center_x {
            ('└', '┐')
        } else {
            ('┘', '┌')
        };
        set_char(&mut canvas, from_center_x, middle_y, from_corner);
        set_char(&mut canvas, to_center_x, middle_y, to_corner);
    }
    for y in middle_y + 1..to_top_y {
        set_char(&mut canvas, to_center_x, y, line_vertical);
    }
    if relationship.marker_at == MarkerAt::To {
        let marker = marker_shape(relationship.relationship_type, MarkerDirection::Down);
        set_char(&mut canvas, to_center_x, to_top_y - 1, marker);
    }
}

/// A relationship whose target sits above its source: up from the source, across, and into the target's bottom.
fn route_up(
    mut canvas: &mut Canvas,
    relationship: &ClassRelationship,
    from: &PlacedClass,
    to: &PlacedClass,
    from_center_x: i32,
    to_center_x: i32,
    total_height: i32,
    line_horizontal: char,
    line_vertical: char,
) {
    let from_top_y = from.y;
    let to_bottom_y = to.y + to.height - 1;
    let middle_y = to_bottom_y + (from_top_y - to_bottom_y) / 2;
    for y in (middle_y..from_top_y).rev() {
        set_char(&mut canvas, from_center_x, y, line_vertical);
    }
    if from_center_x != to_center_x {
        for x in from_center_x.min(to_center_x)..=from_center_x.max(to_center_x) {
            set_char(&mut canvas, x, middle_y, line_horizontal);
        }
        if middle_y >= 0 && middle_y < total_height {
            let (from_corner, to_corner) = if from_center_x < to_center_x {
                ('┌', '┘')
            } else {
                ('┐', '└')
            };
            set_char(&mut canvas, from_center_x, middle_y, from_corner);
            set_char(&mut canvas, to_center_x, middle_y, to_corner);
        }
    }
    if middle_y - 1 > to_bottom_y {
        for y in ((to_bottom_y + 1)..middle_y).rev() {
            set_char(&mut canvas, to_center_x, y, line_vertical);
        }
    }
    if relationship.marker_at == MarkerAt::From {
        let marker = marker_shape(relationship.relationship_type, MarkerDirection::Up);
        set_char(&mut canvas, from_center_x, from_top_y - 1, marker);
    }
    if relationship.marker_at == MarkerAt::To {
        let hierarchical = matches!(
            relationship.relationship_type,
            RelationshipType::Inheritance | RelationshipType::Realization
        );
        let direction = if hierarchical {
            MarkerDirection::Down
        } else {
            MarkerDirection::Up
        };
        let marker = marker_shape(relationship.relationship_type, direction);
        set_char(&mut canvas, to_center_x, to_bottom_y + 1, marker);
    }
}

/// A relationship between classes that share rows: it goes below both boxes and comes back up.
fn route_detour(
    mut canvas: &mut Canvas,
    relationship: &ClassRelationship,
    to: &PlacedClass,
    from_center_x: i32,
    to_center_x: i32,
    from_bottom_y: i32,
    total_width: i32,
    line_horizontal: char,
    line_vertical: char,
) {
    let detour_y = from_bottom_y.max(to.y + to.height - 1) + 2;
    increase_size(&mut canvas, total_width, detour_y + 1);
    for y in from_bottom_y + 1..=detour_y {
        set_char(&mut canvas, from_center_x, y, line_vertical);
    }
    for x in from_center_x.min(to_center_x)..=from_center_x.max(to_center_x) {
        set_char(&mut canvas, x, detour_y, line_horizontal);
    }
    if to.y + to.height < detour_y {
        for y in (to.y + to.height..detour_y).rev() {
            set_char(&mut canvas, to_center_x, y, line_vertical);
        }
    }
    if relationship.marker_at == MarkerAt::From {
        let marker = marker_shape(relationship.relationship_type, MarkerDirection::Down);
        set_char(&mut canvas, from_center_x, from_bottom_y + 1, marker);
    }
    if relationship.marker_at == MarkerAt::To {
        let marker = marker_shape(relationship.relationship_type, MarkerDirection::Up);
        set_char(&mut canvas, to_center_x, to.y + to.height, marker);
    }
}

/// A relationship's label, centred on the gap between its two boxes, moved to a clear row if the
/// first row would cover a box.
fn draw_label(
    mut canvas: &mut Canvas,
    label: &str,
    placed: &[Option<PlacedClass>],
    excluded: [usize; 2],
    from: &PlacedClass,
    to: &PlacedClass,
    from_bottom_y: i32,
    to_top_y: i32,
    from_center_x: i32,
    to_center_x: i32,
) {
    let lines: Vec<&str> = split_lines(label).collect();
    let max_label_width = lines
        .iter()
        .map(|line| display_width(line) as i32)
        .max()
        .unwrap_or(0)
        + 2;
    let (base_middle_y, ideal_middle_x) = if from_bottom_y < to_top_y {
        (
            i32::midpoint(from_bottom_y, to_top_y),
            i32::midpoint(from_center_x, to_center_x),
        )
    } else if to.y + to.height - 1 < from.y {
        let to_bottom_y = to.y + to.height - 1;
        (
            i32::midpoint(to_bottom_y, from.y),
            i32::midpoint(from_center_x, to_center_x),
        )
    } else {
        (
            from_bottom_y.max(to.y + to.height - 1) + 2,
            i32::midpoint(from_center_x, to_center_x),
        )
    };
    let mut label_y = base_middle_y;
    let half_height = lines.len() as i32 / 2;
    let mut label_in_box = false;
    for (line_index, _) in lines.iter().enumerate() {
        let y = label_y - half_height + line_index as i32;
        let label_start = (ideal_middle_x - max_label_width / 2).max(0);
        for x in label_start..label_start + max_label_width {
            if inside_box(&placed, x, y, excluded) {
                label_in_box = true;
                break;
            }
        }
        if label_in_box {
            break;
        }
    }
    if label_in_box {
        let gap_top = from_bottom_y + 1;
        let gap_bottom = to_top_y - 1;
        if gap_top <= gap_bottom {
            for y in gap_top..=gap_bottom {
                let label_start = (ideal_middle_x - max_label_width / 2).max(0);
                let clear = (label_start..label_start + max_label_width)
                    .all(|x| !inside_box(&placed, x, y, excluded));
                if clear {
                    label_y = y;
                    break;
                }
            }
        }
    }
    let start_y = label_y - half_height;
    for (line_index, line) in lines.iter().enumerate() {
        let cells = to_cells(&format!(" {line} "));
        let label_start = (ideal_middle_x - cells.len() as i32 / 2).max(0);
        let y = start_y + line_index as i32;
        let label_end = label_start + cells.len() as i32;
        if label_end > 0 && y >= 0 {
            increase_size(&mut canvas, label_end.max(1), (y + 1).max(1));
        }
        for (cell_index, cell) in cells.into_iter().enumerate() {
            let x = label_start + cell_index as i32;
            if x >= 0 && y >= 0 {
                set_cell(&mut canvas, x, y, cell);
            }
        }
    }
}
