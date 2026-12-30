//! Mermaid sequence-diagram parser and column-based terminal renderer.

use crate::mermaid::{
    canvas::{Canvas, Cell, to_cells},
    text::{display_width, line_count, max_line_width, split_lines},
};

pub mod parser;

const H: char = '─';
const V: char = '│';
const TL: char = '┌';
const TR: char = '┐';
const BL: char = '└';
const BR: char = '┘';
/// Junction where a lifeline leaves the actor box above it.
const JT: char = '┬';
/// Junction where a lifeline enters the actor box below it.
const JB: char = '┴';
const JL: char = '├';
const JR: char = '┤';
const DASHED: char = '╌';

/// Kind of an actor declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActorKind {
    Participant,
    Actor,
}

/// Actor or participant in declaration order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Actor {
    pub id: String,
    pub label: String,
    pub kind: ActorKind,
}

/// Complete message operator, preserving its line and arrowhead spellings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageArrowKind {
    SolidFilled,
    DashedFilled,
    SolidOpen,
    DashedOpen,
    SolidCross,
    DashedCross,
}

impl MessageArrowKind {
    fn from_operator(operator: &str) -> Option<Self> {
        Some(match operator {
            "->>" => Self::SolidFilled,
            "-->>" => Self::DashedFilled,
            "->" | "-)" => Self::SolidOpen,
            "-->" | "--)" => Self::DashedOpen,
            "-x" => Self::SolidCross,
            "--x" => Self::DashedCross,
            _ => return None,
        })
    }

    const fn dashed(self) -> bool {
        matches!(
            self,
            Self::DashedFilled | Self::DashedOpen | Self::DashedCross
        )
    }

    const fn filled(self) -> bool {
        matches!(
            self,
            Self::SolidFilled | Self::DashedFilled | Self::SolidCross | Self::DashedCross
        )
    }
}

/// Chronological message between two actors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub from: String,
    pub to: String,
    pub label: String,
    pub arrow: MessageArrowKind,
    pub activate: bool,
    pub deactivate: bool,
}

/// Sequence block keyword.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockKind {
    Loop,
    Alt,
    Opt,
    Par,
    Critical,
    Break,
    Rect,
}

impl BlockKind {
    fn from_keyword(keyword: &str) -> Self {
        match keyword {
            "loop" => Self::Loop,
            "alt" => Self::Alt,
            "opt" => Self::Opt,
            "par" => Self::Par,
            "critical" => Self::Critical,
            "break" => Self::Break,
            "rect" => Self::Rect,
            _ => unreachable!("sequence parser only accepts known block keywords"),
        }
    }

    const fn keyword(self) -> &'static str {
        match self {
            Self::Loop => "loop",
            Self::Alt => "alt",
            Self::Opt => "opt",
            Self::Par => "par",
            Self::Critical => "critical",
            Self::Break => "break",
            Self::Rect => "rect",
        }
    }
}

/// Divider inside an `alt`, `par`, or `critical` block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockDivider {
    pub index: usize,
    pub label: String,
}

/// Structural frame spanning a range of messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub kind: BlockKind,
    pub label: String,
    pub start_index: usize,
    pub end_index: usize,
    pub dividers: Vec<BlockDivider>,
}

/// Placement of a note relative to its actor lifeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotePosition {
    Left,
    Right,
    Over,
}

/// Note attached to one or more actors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub actor_ids: Vec<String>,
    pub text: String,
    pub position: NotePosition,
    pub after_index: i32,
}

/// Parsed logical sequence diagram.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SequenceDiagram {
    pub actors: Vec<Actor>,
    pub messages: Vec<Message>,
    pub blocks: Vec<Block>,
    pub notes: Vec<Note>,
}

#[derive(Debug)]
struct NoteLayout {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    lines: Vec<String>,
}

/// Render a Mermaid sequence diagram with box-drawing characters.
pub fn render(text: &str) -> String {
    let diagram = parser::parse_sequence_diagram(text);
    if diagram.actors.is_empty() {
        return String::new();
    }

    let actor_index = |id: &str| diagram.actors.iter().position(|actor| actor.id == id);
    let box_pad = 1_i32;
    let actor_box_widths: Vec<i32> = diagram
        .actors
        .iter()
        .map(|actor| max_line_width(&actor.label) as i32 + 2 * box_pad + 2)
        .collect();
    let half_box: Vec<i32> = actor_box_widths
        .iter()
        .map(|width| (width + 1) / 2)
        .collect();
    let actor_box_h = diagram
        .actors
        .iter()
        .map(|actor| line_count(&actor.label) as i32 + 2)
        .max()
        .unwrap_or(3)
        .max(3);

    let mut adjacent_max_width = vec![0_i32; diagram.actors.len().saturating_sub(1)];
    for message in &diagram.messages {
        let (Some(from), Some(to)) = (actor_index(&message.from), actor_index(&message.to)) else {
            continue;
        };
        if from == to {
            continue;
        }
        let low = from.min(to);
        let high = from.max(to);
        let needed = max_line_width(&message.label) as i32 + 4;
        let gaps = (high - low) as i32;
        let per_gap = (needed + gaps - 1) / gaps;
        for gap in &mut adjacent_max_width[low..high] {
            *gap = (*gap).max(per_gap);
        }
    }

    let mut lifeline_x = vec![half_box[0]];
    for index in 1..diagram.actors.len() {
        let gap = (half_box[index - 1] + half_box[index] + 2)
            .max(adjacent_max_width[index - 1] + 2)
            .max(10);
        lifeline_x.push(lifeline_x[index - 1] + gap);
    }

    let (
        message_arrow_y,
        message_label_y,
        block_start_y,
        block_end_y,
        divider_y,
        note_positions,
        footer_y,
    ) = place_rows(&diagram, &actor_index, actor_box_h, &lifeline_x);
    let (mut canvas, total_width) = paint_skeleton(
        &diagram,
        &actor_index,
        &lifeline_x,
        &half_box,
        actor_box_h,
        footer_y,
        &note_positions,
        box_pad,
    );
    draw_messages(
        &mut canvas,
        &diagram,
        &actor_index,
        &lifeline_x,
        &message_arrow_y,
        &message_label_y,
        total_width,
    );
    draw_blocks(
        &mut canvas,
        &diagram,
        &actor_index,
        &lifeline_x,
        &block_start_y,
        &block_end_y,
        &divider_y,
        total_width,
    );
    draw_notes(&mut canvas, note_positions);
    canvas.render()
}

/// Lays out the message rows, the blocks, the dividers and the notes, top to bottom.
fn place_rows(
    diagram: &SequenceDiagram,
    actor_index: &impl Fn(&str) -> Option<usize>,
    actor_box_h: i32,
    lifeline_x: &[i32],
) -> (
    Vec<i32>,
    Vec<i32>,
    Vec<Option<i32>>,
    Vec<Option<i32>>,
    Vec<Vec<Option<i32>>>,
    Vec<NoteLayout>,
    i32,
) {
    let mut message_arrow_y = vec![0_i32; diagram.messages.len()];
    let mut message_label_y = vec![0_i32; diagram.messages.len()];
    let mut block_start_y = vec![None; diagram.blocks.len()];
    let mut block_end_y = vec![None; diagram.blocks.len()];
    let mut divider_y: Vec<Vec<Option<i32>>> = diagram
        .blocks
        .iter()
        .map(|block| vec![None; block.dividers.len()])
        .collect();
    let mut note_positions = Vec::<NoteLayout>::new();
    let mut current_y = actor_box_h;

    for message_index in 0..diagram.messages.len() {
        for (block_index, block) in diagram.blocks.iter().enumerate() {
            if block.start_index == message_index {
                current_y += 2;
                block_start_y[block_index] = Some(current_y - 1);
            }
        }
        for (block_index, block) in diagram.blocks.iter().enumerate() {
            for (divider_index, divider) in block.dividers.iter().enumerate() {
                if divider.index == message_index {
                    current_y += 1;
                    divider_y[block_index][divider_index] = Some(current_y);
                    current_y += 1;
                }
            }
        }

        current_y += 1;
        let message = &diagram.messages[message_index];
        let message_lines = line_count(&message.label) as i32;
        if message.from == message.to {
            message_label_y[message_index] = current_y + 1;
            message_arrow_y[message_index] = current_y;
            current_y += 2 + message_lines;
        } else {
            message_label_y[message_index] = current_y;
            message_arrow_y[message_index] = current_y + message_lines;
            current_y += message_lines + 1;
        }

        for note in diagram
            .notes
            .iter()
            .filter(|note| note.after_index == message_index as i32)
        {
            current_y += 1;
            let lines: Vec<String> = split_lines(&note.text).map(str::to_owned).collect();
            let note_width = lines
                .iter()
                .map(|line| display_width(line) as i32)
                .max()
                .unwrap_or(0)
                + 4;
            let note_height = lines.len() as i32 + 2;
            let actor = note
                .actor_ids
                .first()
                .and_then(|id| actor_index(id))
                .unwrap_or(0);
            let mut x = match note.position {
                NotePosition::Left => lifeline_x[actor] - note_width - 1,
                NotePosition::Right => lifeline_x[actor] + 2,
                NotePosition::Over => {
                    if let Some(other) = note.actor_ids.get(1).and_then(|id| actor_index(id)) {
                        (lifeline_x[actor] + lifeline_x[other]).div_euclid(2)
                            - note_width.div_euclid(2)
                    } else {
                        lifeline_x[actor] - note_width.div_euclid(2)
                    }
                }
            };
            x = x.max(0);
            note_positions.push(NoteLayout {
                x,
                y: current_y,
                width: note_width,
                height: note_height,
                lines,
            });
            current_y += note_height;
        }

        for (block_index, block) in diagram.blocks.iter().enumerate() {
            if block.end_index == message_index {
                current_y += 1;
                block_end_y[block_index] = Some(current_y);
                current_y += 1;
            }
        }
    }

    current_y += 1;
    let footer_y = current_y;
    (
        message_arrow_y,
        message_label_y,
        block_start_y,
        block_end_y,
        divider_y,
        note_positions,
        footer_y,
    )
}

/// Sizes the canvas, then draws the lifelines and the actor boxes on it.
fn paint_skeleton(
    diagram: &SequenceDiagram,
    actor_index: &impl Fn(&str) -> Option<usize>,
    lifeline_x: &[i32],
    half_box: &[i32],
    actor_box_h: i32,
    footer_y: i32,
    note_positions: &[NoteLayout],
    box_pad: i32,
) -> (Canvas, i32) {
    let total_height = footer_y + actor_box_h;
    let mut total_width =
        lifeline_x.last().copied().unwrap_or(0) + half_box.last().copied().unwrap_or(0) + 2;
    for message in &diagram.messages {
        if message.from == message.to
            && let Some(from) = actor_index(&message.from)
        {
            let self_right = lifeline_x[from] + 6 + 2 + display_width(&message.label) as i32;
            total_width = total_width.max(self_right + 1);
        }
    }
    for note in note_positions {
        total_width = total_width.max(note.x + note.width + 1);
    }

    let mut canvas = Canvas::new(total_width + 1, total_height);

    for &x in lifeline_x {
        for y in actor_box_h..=footer_y {
            set_cell(&mut canvas, x, y, V);
        }
    }
    for (index, actor) in diagram.actors.iter().enumerate() {
        draw_actor_box(&mut canvas, lifeline_x[index], 0, &actor.label, box_pad);
        draw_actor_box(
            &mut canvas,
            lifeline_x[index],
            footer_y,
            &actor.label,
            box_pad,
        );
        set_cell(&mut canvas, lifeline_x[index], actor_box_h - 1, JT);
        set_cell(&mut canvas, lifeline_x[index], footer_y, JB);
    }

    (canvas, total_width)
}

/// Draws every message: a self-loop through `draw_self_message`, any other arrow through `draw_arrow`.
fn draw_messages(
    canvas: &mut Canvas,
    diagram: &SequenceDiagram,
    actor_index: &impl Fn(&str) -> Option<usize>,
    lifeline_x: &[i32],
    message_arrow_y: &[i32],
    message_label_y: &[i32],
    total_width: i32,
) {
    for (message_index, message) in diagram.messages.iter().enumerate() {
        let (Some(from_index), Some(to_index)) =
            (actor_index(&message.from), actor_index(&message.to))
        else {
            continue;
        };
        let from_x = lifeline_x[from_index];
        let to_x = lifeline_x[to_index];
        let line_char = if message.arrow.dashed() { DASHED } else { H };
        if from_index == to_index {
            draw_self_message(
                canvas,
                message,
                from_x,
                message_arrow_y,
                message_index,
                line_char,
                total_width,
            );
        } else {
            draw_arrow(
                canvas,
                message,
                from_x,
                to_x,
                message_label_y,
                message_arrow_y,
                message_index,
                line_char,
                total_width,
            );
        }
    }
}

/// One message from an actor back to itself: a loop to the right of its lifeline.
fn draw_self_message(
    canvas: &mut Canvas,
    message: &Message,
    from_x: i32,
    message_arrow_y: &[i32],
    message_index: usize,
    line_char: char,
    total_width: i32,
) {
    let y = message_arrow_y[message_index];
    let loop_width = 4;
    set_cell(canvas, from_x, y, JL);
    for x in from_x + 1..from_x + loop_width {
        set_cell(canvas, x, y, line_char);
    }
    set_cell(canvas, from_x + loop_width, y, TR);
    set_cell(canvas, from_x + loop_width, y + 1, V);
    let cells = to_cells(&message.label);
    set_cells(
        canvas,
        from_x + loop_width + 2,
        y + 1,
        &cells,
        0,
        total_width,
    );
    let arrow = if message.arrow.filled() { '◀' } else { '◁' };
    set_cell(canvas, from_x, y + 2, arrow);
    for x in from_x + 1..from_x + loop_width {
        set_cell(canvas, x, y + 2, line_char);
    }
    set_cell(canvas, from_x + loop_width, y + 2, BR);
}

/// One message between two different actors: the label above a line that ends in an arrowhead.
fn draw_arrow(
    canvas: &mut Canvas,
    message: &Message,
    from_x: i32,
    to_x: i32,
    message_label_y: &[i32],
    message_arrow_y: &[i32],
    message_index: usize,
    line_char: char,
    total_width: i32,
) {
    let label_y = message_label_y[message_index];
    let arrow_y = message_arrow_y[message_index];
    let midpoint = (from_x + to_x).div_euclid(2);
    for (line_index, line) in split_lines(&message.label).enumerate() {
        let cells = to_cells(line);
        let start = midpoint - (cells.len() as i32).div_euclid(2);
        set_cells(
            canvas,
            start,
            label_y + line_index as i32,
            &cells,
            0,
            total_width,
        );
    }
    if from_x < to_x {
        for x in from_x + 1..to_x {
            set_cell(canvas, x, arrow_y, line_char);
        }
        let arrow = if message.arrow.filled() { '▶' } else { '▷' };
        set_cell(canvas, to_x, arrow_y, arrow);
    } else {
        for x in to_x + 1..from_x {
            set_cell(canvas, x, arrow_y, line_char);
        }
        let arrow = if message.arrow.filled() { '◀' } else { '◁' };
        set_cell(canvas, to_x, arrow_y, arrow);
    }
}

/// The blocks: their frames, headers, and dividers.
fn draw_blocks(
    canvas: &mut Canvas,
    diagram: &SequenceDiagram,
    actor_index: &impl Fn(&str) -> Option<usize>,
    lifeline_x: &[i32],
    block_start_y: &[Option<i32>],
    block_end_y: &[Option<i32>],
    divider_y: &[Vec<Option<i32>>],
    total_width: i32,
) {
    for (block_index, block) in diagram.blocks.iter().enumerate() {
        let (Some(top), Some(bottom)) = (block_start_y[block_index], block_end_y[block_index])
        else {
            continue;
        };
        let mut minimum = total_width;
        let mut maximum = 0;
        for message_index in block.start_index..=block.end_index {
            let Some(message) = diagram.messages.get(message_index) else {
                break;
            };
            let from = actor_index(&message.from).unwrap_or(0);
            let to = actor_index(&message.to).unwrap_or(0);
            minimum = minimum.min(lifeline_x[from.min(to)]);
            maximum = maximum.max(lifeline_x[from.max(to)]);
        }
        let left = (minimum - 4).max(0);
        let right = (maximum + 4).min(total_width - 1);
        set_cell(canvas, left, top, TL);
        for x in left + 1..right {
            set_cell(canvas, x, top, H);
        }
        set_cell(canvas, right, top, TR);
        let header = if block.label.is_empty() {
            block.kind.keyword().to_owned()
        } else {
            format!("{} [{}]", block.kind.keyword(), block.label)
        };
        for (line_index, line) in split_lines(&header).enumerate() {
            let y = top + line_index as i32;
            if y >= bottom {
                break;
            }
            let cells = to_cells(line);
            set_cells(canvas, left + 1, y, &cells, left + 1, right);
        }
        set_cell(canvas, left, bottom, BL);
        for x in left + 1..right {
            set_cell(canvas, x, bottom, H);
        }
        set_cell(canvas, right, bottom, BR);
        for y in top + 1..bottom {
            set_cell(canvas, left, y, V);
            set_cell(canvas, right, y, V);
        }
        for (divider_index, divider) in block.dividers.iter().enumerate() {
            let Some(y) = divider_y[block_index][divider_index] else {
                continue;
            };
            set_cell(canvas, left, y, JL);
            for x in left + 1..right {
                set_cell(canvas, x, y, DASHED);
            }
            set_cell(canvas, right, y, JR);
            if !divider.label.is_empty() {
                let cells = to_cells(&format!("[{}]", divider.label));
                set_cells(canvas, left + 1, y, &cells, left + 1, right);
            }
        }
    }
}

/// The notes: a box of their lines beside or over a lifeline.
fn draw_notes(canvas: &mut Canvas, note_positions: Vec<NoteLayout>) {
    for note in note_positions {
        canvas.ensure_size(note.x + note.width + 1, note.y + note.height + 1);
        set_cell(canvas, note.x, note.y, TL);
        for offset in 1..note.width - 1 {
            set_cell(canvas, note.x + offset, note.y, H);
        }
        set_cell(canvas, note.x + note.width - 1, note.y, TR);
        for (line_index, line) in note.lines.iter().enumerate() {
            let y = note.y + 1 + line_index as i32;
            set_cell(canvas, note.x, y, V);
            set_cell(canvas, note.x + note.width - 1, y, V);
            let cells = to_cells(line);
            let limit = canvas.width();
            set_cells(canvas, note.x + 2, y, &cells, 0, limit);
        }
        let bottom = note.y + note.height - 1;
        set_cell(canvas, note.x, bottom, BL);
        for offset in 1..note.width - 1 {
            set_cell(canvas, note.x + offset, bottom, H);
        }
        set_cell(canvas, note.x + note.width - 1, bottom, BR);
    }
}

fn set_cell(canvas: &mut Canvas, x: i32, y: i32, ch: char) {
    if canvas.in_bounds(x, y) {
        canvas.set(x, y, Cell::from(ch));
    }
}

fn set_cells(
    canvas: &mut Canvas,
    x_start: i32,
    y: i32,
    cells: &[Cell],
    minimum_x: i32,
    maximum_x_exclusive: i32,
) {
    let limit = maximum_x_exclusive.min(canvas.width());
    for (index, cell) in cells.iter().enumerate() {
        if cell.is_wide_pad() {
            continue;
        }
        let x = x_start + index as i32;
        let wide = cells.get(index + 1).is_some_and(Cell::is_wide_pad);
        if x < minimum_x || x + i32::from(wide) >= limit {
            continue;
        }
        if canvas.in_bounds(x, y) {
            canvas.set(x, y, cell.clone());
            if wide {
                canvas.set(x + 1, y, Cell::WIDE_PAD);
            }
        }
    }
}

fn draw_actor_box(canvas: &mut Canvas, center_x: i32, top_y: i32, label: &str, box_pad: i32) {
    let lines: Vec<&str> = split_lines(label).collect();
    let maximum_width = max_line_width(label) as i32;
    let width = maximum_width + 2 * box_pad + 2;
    let height = lines.len() as i32 + 2;
    let left = center_x - width.div_euclid(2);
    set_cell(canvas, left, top_y, TL);
    for offset in 1..width - 1 {
        set_cell(canvas, left + offset, top_y, H);
    }
    set_cell(canvas, left + width - 1, top_y, TR);
    for (index, line) in lines.iter().enumerate() {
        let row = top_y + 1 + index as i32;
        set_cell(canvas, left, row, V);
        set_cell(canvas, left + width - 1, row, V);
        let cells = to_cells(line);
        let start = left + 1 + box_pad + (maximum_width - cells.len() as i32).div_euclid(2);
        let limit = canvas.width();
        set_cells(canvas, start, row, &cells, 0, limit);
    }
    let bottom = top_y + height - 1;
    set_cell(canvas, left, bottom, BL);
    for offset in 1..width - 1 {
        set_cell(canvas, left + offset, bottom, H);
    }
    set_cell(canvas, left + width - 1, bottom, BR);
}
