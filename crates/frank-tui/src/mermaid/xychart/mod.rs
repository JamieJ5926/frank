pub mod parser;

use parser::parse_xy_chart;

use super::{
    canvas::{Canvas, Cell, to_cells},
    text::display_width,
};

const PLOT_WIDTH: i32 = 60;
const PLOT_HEIGHT: i32 = 20;

/// Inclusive numeric bounds for an axis.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AxisRange {
    /// Lower axis bound.
    pub min: f64,
    /// Upper axis bound.
    pub max: f64,
}

/// Categorical or numeric axis configuration.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct XyAxis {
    /// Optional axis title.
    pub title: Option<String>,
    /// Optional categorical labels.
    pub categories: Option<Vec<String>>,
    /// Optional numeric bounds.
    pub range: Option<AxisRange>,
}

/// Kind of data series drawn on an XY chart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeriesType {
    /// Filled bars.
    Bar,
    /// Staircase line.
    Line,
}

/// One bar or line data series.
#[derive(Clone, Debug, PartialEq)]
pub struct XyChartSeries {
    /// Rendering kind of this series.
    pub kind: SeriesType,
    /// Values in category order.
    pub data: Vec<f64>,
}

/// Parsed Mermaid XY chart.
#[derive(Clone, Debug, PartialEq)]
pub struct XyChart {
    /// Optional centered chart title.
    pub title: Option<String>,
    /// Whether axes are rotated into horizontal orientation.
    pub horizontal: bool,
    /// Category or numeric x-axis.
    pub x_axis: XyAxis,
    /// Value y-axis.
    pub y_axis: XyAxis,
    /// Data series in source order.
    pub series: Vec<XyChartSeries>,
}

const H_LINE: char = '─';
const V_LINE: char = '│';
const ORIGIN: char = '┼';
const Y_TICK: char = '┤';
const X_TICK: char = '┬';
const BAR: char = '█';
const GRID: char = '·';
const CORNER_TL: char = '╭';
const CORNER_TR: char = '╮';
const CORNER_BL: char = '╰';
const CORNER_BR: char = '╯';

/// Render Mermaid `xychart-beta` source as a Unicode chart.
pub fn render(text: &str) -> String {
    let chart = parse_xy_chart(text);
    if chart.horizontal {
        render_horizontal(&chart)
    } else {
        render_vertical(&chart)
    }
}

fn render_vertical(chart: &XyChart) -> String {
    let data_count = data_count(chart);
    if data_count == 0 {
        return String::new();
    }
    let y_range = chart.y_axis.range.unwrap_or(AxisRange {
        min: 0.0,
        max: 100.0,
    });
    let y_ticks = nice_tick_values(y_range.min, y_range.max);
    let y_labels: Vec<_> = y_ticks
        .iter()
        .map(|&value| format_tick_value(value))
        .collect();
    let y_gutter = y_labels
        .iter()
        .map(|label| display_width(label) as i32)
        .max()
        .unwrap_or(0)
        + 1;
    let plot_width = PLOT_WIDTH.max(data_count * 6);
    let plot_height = PLOT_HEIGHT;
    let band_width = plot_width / data_count;
    let category_labels = category_labels(chart, data_count);
    let has_title = chart.title.is_some();
    let has_x_title = chart.x_axis.title.is_some();
    let has_legend = chart.series.len() > 1;
    let title_row = if has_title { 0 } else { -1 };
    let plot_top = if has_title { 2 } else { 0 } + i32::from(has_legend);
    let plot_left = y_gutter + 1;
    let total_width = plot_left + band_width * data_count + 2;
    let x_axis_row = plot_top + plot_height;
    let x_label_row = x_axis_row + 1;
    let x_title_row = if has_x_title { x_label_row + 1 } else { -1 };
    let total_height = x_label_row + 1 + i32::from(has_x_title);
    let mut canvas = Canvas::new(total_width, total_height);
    let value_to_row = |value: f64| {
        let denominator = y_range.max - y_range.min;
        let t = (value - y_range.min) / if denominator == 0.0 { 1.0 } else { denominator };
        // A value outside the stated axis used to round to i32::MAX and the bar fill
        // walked that many rows. The row stays inside the plot.
        let row = js_round_i32(t * f64::from(plot_height - 1));
        row.clamp(0, plot_height - 1)
    };
    let band_center = |index: i32| {
        plot_left + ((f64::from(band_width) * (f64::from(index) + 0.5)).floor() as i32)
    };

    if let Some(title) = chart.title.as_deref().filter(|_| title_row >= 0) {
        write_text(
            &mut canvas,
            title_row,
            centered_start(total_width, title),
            title,
        );
    }
    if has_legend {
        draw_legend(&mut canvas, chart, i32::from(has_title), total_width);
    }
    for row in 0..plot_height {
        let display_row = plot_top + plot_height - 1 - row;
        set(&mut canvas, display_row, plot_left - 1, V_LINE);
    }
    set(&mut canvas, x_axis_row, plot_left - 1, ORIGIN);
    for (&tick, label) in y_ticks.iter().zip(&y_labels) {
        let row = value_to_row(tick);
        if !(0..plot_height).contains(&row) {
            continue;
        }
        let display_row = plot_top + plot_height - 1 - row;
        set(
            &mut canvas,
            display_row,
            plot_left - 1,
            if row == 0 { ORIGIN } else { Y_TICK },
        );
        write_text(
            &mut canvas,
            display_row,
            (y_gutter - display_width(label) as i32).max(0),
            label,
        );
    }
    for column in plot_left..plot_left + band_width * data_count {
        set(&mut canvas, x_axis_row, column, H_LINE);
    }
    for index in 0..data_count {
        let center = band_center(index);
        set(&mut canvas, x_axis_row, center, X_TICK);
        let label = category_labels
            .get(index as usize)
            .map_or("", String::as_str);
        write_text(
            &mut canvas,
            x_label_row,
            (center - display_width(label) as i32 / 2).max(0),
            label,
        );
    }
    if let Some(title) = chart.x_axis.title.as_deref().filter(|_| x_title_row >= 0) {
        write_text(
            &mut canvas,
            x_title_row,
            centered_start(total_width, title),
            title,
        );
    }
    for &tick in &y_ticks {
        let row = value_to_row(tick);
        if !(0..plot_height).contains(&row) {
            continue;
        }
        let display_row = plot_top + plot_height - 1 - row;
        for column in plot_left..plot_left + band_width * data_count {
            if get(&canvas, display_row, column) == ' ' {
                set(&mut canvas, display_row, column, GRID);
            }
        }
    }
    let bars: Vec<_> = chart
        .series
        .iter()
        .filter(|series| series.kind == SeriesType::Bar)
        .collect();
    if !bars.is_empty() {
        let bar_count = bars.len() as i32;
        let usable = (band_width - 2).max(1);
        let single_width = (usable / bar_count).clamp(1, 8);
        let group_width = single_width * bar_count + bar_count - 1;
        let base_row = value_to_row(y_range.min.max(0.0));
        for (bar_index, series) in bars.iter().enumerate() {
            for (index, &value) in series.data.iter().enumerate() {
                let center = band_center(index as i32);
                let group_left = center - group_width / 2;
                let bar_x = group_left + bar_index as i32 * (single_width + 1);
                let value_row = value_to_row(value);
                for row in base_row.min(value_row)..=base_row.max(value_row) {
                    let display_row = plot_top + plot_height - 1 - row;
                    for column in bar_x..bar_x + single_width {
                        set(&mut canvas, display_row, column, BAR);
                    }
                }
            }
        }
    }
    for series in chart
        .series
        .iter()
        .filter(|series| series.kind == SeriesType::Line)
    {
        if !series.data.is_empty() {
            draw_staircase_line(
                &mut canvas,
                &series.data,
                &band_center,
                &value_to_row,
                plot_top,
                plot_height,
                plot_left,
                band_width * data_count,
            );
        }
    }
    canvas_to_string(&canvas)
}

fn render_horizontal(chart: &XyChart) -> String {
    let data_count = data_count(chart);
    if data_count == 0 {
        return String::new();
    }
    let y_range = chart.y_axis.range.unwrap_or(AxisRange {
        min: 0.0,
        max: 100.0,
    });
    let value_ticks = nice_tick_values(y_range.min, y_range.max);
    let category_labels = category_labels(chart, data_count);
    let category_gutter = category_labels
        .iter()
        .map(|label| display_width(label) as i32)
        .max()
        .unwrap_or(0)
        + 1;
    let plot_width = PLOT_WIDTH.max(40);
    let band_height = (PLOT_HEIGHT / data_count).max(2);
    let plot_height = band_height * data_count;
    let has_title = chart.title.is_some();
    let has_y_title = chart.y_axis.title.is_some();
    let has_legend = chart.series.len() > 1;
    let plot_top = if has_title { 2 } else { 0 } + i32::from(has_legend);
    let plot_left = category_gutter + 1;
    let total_width = plot_left + plot_width + 2;
    let total_height = plot_top + plot_height + 2 + i32::from(has_y_title);
    let x_axis_row = plot_top + plot_height;
    let mut canvas = Canvas::new(total_width, total_height);
    let value_to_column = |value: f64| {
        let denominator = y_range.max - y_range.min;
        let t = (value - y_range.min) / if denominator == 0.0 { 1.0 } else { denominator };
        let column = js_round_i32(t * f64::from(plot_width - 1));
        plot_left + column.clamp(0, plot_width - 1)
    };
    let band_middle =
        |index: i32| plot_top + (f64::from(band_height) * (f64::from(index) + 0.5)).floor() as i32;
    if let Some(title) = chart.title.as_deref() {
        write_text(&mut canvas, 0, centered_start(total_width, title), title);
    }
    if has_legend {
        draw_legend(&mut canvas, chart, i32::from(has_title), total_width);
    }
    for row in plot_top..plot_top + plot_height {
        set(&mut canvas, row, plot_left - 1, V_LINE);
    }
    set(&mut canvas, x_axis_row, plot_left - 1, ORIGIN);
    for index in 0..data_count {
        let middle = band_middle(index);
        let label = category_labels
            .get(index as usize)
            .map_or("", String::as_str);
        write_text(
            &mut canvas,
            middle,
            (category_gutter - display_width(label) as i32).max(0),
            label,
        );
    }
    for column in plot_left..plot_left + plot_width {
        set(&mut canvas, x_axis_row, column, H_LINE);
    }
    for &tick in &value_ticks {
        let column = value_to_column(tick);
        if !(plot_left..plot_left + plot_width).contains(&column) {
            continue;
        }
        set(&mut canvas, x_axis_row, column, X_TICK);
        let label = format_tick_value(tick);
        write_text(
            &mut canvas,
            x_axis_row + 1,
            column - display_width(&label) as i32 / 2,
            &label,
        );
    }
    if let Some(title) = chart.y_axis.title.as_deref() {
        write_text(
            &mut canvas,
            total_height - 1,
            centered_start(total_width, title),
            title,
        );
    }
    for &tick in &value_ticks {
        let column = value_to_column(tick);
        if !(plot_left..plot_left + plot_width).contains(&column) {
            continue;
        }
        for row in plot_top..plot_top + plot_height {
            if get(&canvas, row, column) == ' ' {
                set(&mut canvas, row, column, GRID);
            }
        }
    }
    let bars: Vec<_> = chart
        .series
        .iter()
        .filter(|series| series.kind == SeriesType::Bar)
        .collect();
    if !bars.is_empty() {
        let bar_count = bars.len() as i32;
        let group_height = bar_count + bar_count - 1;
        let base_column = value_to_column(y_range.min.max(0.0));
        for (bar_index, series) in bars.iter().enumerate() {
            for (index, &value) in series.data.iter().enumerate() {
                let middle = band_middle(index as i32);
                let group_top = middle - group_height / 2;
                let bar_y = group_top + bar_index as i32 * 2;
                let value_column = value_to_column(value);
                for column in base_column.min(value_column)..=base_column.max(value_column) {
                    set(&mut canvas, bar_y, column, BAR);
                }
            }
        }
    }
    for series in chart
        .series
        .iter()
        .filter(|series| series.kind == SeriesType::Line)
    {
        if !series.data.is_empty() {
            draw_horizontal_staircase_line(
                &mut canvas,
                &series.data,
                &band_middle,
                &value_to_column,
                plot_top,
                plot_height,
                plot_left,
                plot_width,
            );
        }
    }
    canvas_to_string(&canvas)
}

#[allow(
    clippy::too_many_arguments,
    reason = "coordinate transforms and drawing contexts are kept unpacked for locality"
)]
fn draw_staircase_line(
    canvas: &mut Canvas,
    data: &[f64],
    band_center: &impl Fn(i32) -> i32,
    value_to_row: &impl Fn(f64) -> i32,
    plot_top: i32,
    plot_height: i32,
    plot_left: i32,
    plot_width: i32,
) {
    let points: Vec<_> = data
        .iter()
        .enumerate()
        .map(|(index, &value)| (band_center(index as i32), value_to_row(value)))
        .collect();
    let mut draw_at = |column: i32, row: i32, character: char| {
        let display_row = plot_top + plot_height - 1 - row;
        if display_row >= 0 && (plot_left..plot_left + plot_width).contains(&column) {
            set(canvas, display_row, column, character);
        }
    };
    if let [point] = points.as_slice() {
        draw_at(point.0, point.1, H_LINE);
        return;
    }
    for (index, &[first, second]) in points.array_windows().enumerate() {
        if first.1 == second.1 {
            for column in first.0..=second.0 {
                draw_at(column, first.1, H_LINE);
            }
            continue;
        }
        let middle = js_round_i32(f64::from(first.0 + second.0) / 2.0);
        let going_up = second.1 > first.1;
        for column in first.0..middle {
            draw_at(column, first.1, H_LINE);
        }
        draw_at(
            middle,
            first.1,
            if going_up { CORNER_BR } else { CORNER_TR },
        );
        for row in first.1.min(second.1) + 1..first.1.max(second.1) {
            draw_at(middle, row, V_LINE);
        }
        draw_at(
            middle,
            second.1,
            if going_up { CORNER_TL } else { CORNER_BL },
        );
        for column in middle + 1..=second.0 {
            draw_at(column, second.1, H_LINE);
        }
        if index == 0 {
            let lead_start = plot_left.max(first.0 - (second.0 - first.0) / 4);
            for column in lead_start..first.0 {
                draw_at(column, first.1, H_LINE);
            }
        }
        if index == points.len() - 2 {
            let trail_end = (plot_left + plot_width - 1).min(second.0 + (second.0 - first.0) / 4);
            for column in second.0 + 1..=trail_end {
                draw_at(column, second.1, H_LINE);
            }
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "coordinate transforms and drawing contexts are kept unpacked for locality"
)]
fn draw_horizontal_staircase_line(
    canvas: &mut Canvas,
    data: &[f64],
    band_middle: &impl Fn(i32) -> i32,
    value_to_column: &impl Fn(f64) -> i32,
    plot_top: i32,
    plot_height: i32,
    plot_left: i32,
    plot_width: i32,
) {
    let points: Vec<_> = data
        .iter()
        .enumerate()
        .map(|(index, &value)| (band_middle(index as i32), value_to_column(value)))
        .collect();
    let mut draw_at = |row: i32, column: i32, character: char| {
        if (plot_top..plot_top + plot_height).contains(&row)
            && (plot_left..plot_left + plot_width).contains(&column)
        {
            set(canvas, row, column, character);
        }
    };
    if let [point] = points.as_slice() {
        draw_at(point.0, point.1, V_LINE);
        return;
    }
    for &[first, second] in points.array_windows() {
        if first.1 == second.1 {
            for row in first.0..=second.0 {
                draw_at(row, first.1, V_LINE);
            }
            continue;
        }
        let middle = js_round_i32(f64::from(first.0 + second.0) / 2.0);
        let going_right = second.1 > first.1;
        for row in first.0..middle {
            draw_at(row, first.1, V_LINE);
        }
        draw_at(
            middle,
            first.1,
            if going_right { CORNER_BL } else { CORNER_BR },
        );
        for column in first.1.min(second.1) + 1..first.1.max(second.1) {
            draw_at(middle, column, H_LINE);
        }
        draw_at(
            middle,
            second.1,
            if going_right { CORNER_TR } else { CORNER_TL },
        );
        for row in middle + 1..=second.0 {
            draw_at(row, second.1, V_LINE);
        }
    }
}

fn draw_legend(canvas: &mut Canvas, chart: &XyChart, row: i32, total_width: i32) {
    let mut bar_index = 0;
    let mut line_index = 0;
    let items: Vec<_> = chart
        .series
        .iter()
        .map(|series| match series.kind {
            SeriesType::Bar => {
                bar_index += 1;
                (BAR, format!("Bar {bar_index}"))
            }
            SeriesType::Line => {
                line_index += 1;
                (H_LINE, format!("Line {line_index}"))
            }
        })
        .collect();
    let total_length = items
        .iter()
        .enumerate()
        .fold(0, |width, (index, (_, label))| {
            width + i32::from(index > 0) * 2 + 2 + display_width(label) as i32
        });
    let mut column =
        ((f64::from(total_width) / 2.0 - f64::from(total_length) / 2.0).floor() as i32).max(0);
    for (index, (symbol, label)) in items.iter().enumerate() {
        if index > 0 {
            column += 2;
        }
        set(canvas, row, column, *symbol);
        column += 2;
        write_text(canvas, row, column, label);
        column += display_width(label) as i32;
    }
}

fn set(canvas: &mut Canvas, row: i32, column: i32, character: char) {
    if canvas.in_bounds(column, row) {
        canvas.set(column, row, Cell::from(character));
    }
}

fn get(canvas: &Canvas, row: i32, column: i32) -> char {
    canvas
        .get(column, row)
        .and_then(Cell::as_char)
        .unwrap_or(' ')
}

fn write_text(canvas: &mut Canvas, row: i32, start_column: i32, text: &str) {
    let cells = to_cells(text);
    for (index, cell) in cells.iter().enumerate() {
        if cell.is_wide_pad() {
            continue;
        }
        let column = start_column + index as i32;
        let wide = cells.get(index + 1).is_some_and(Cell::is_wide_pad);
        if column < 0 || column + i32::from(wide) >= canvas.width() {
            continue;
        }
        canvas.set(column, row, cell.clone());
        if wide {
            canvas.set(column + 1, row, Cell::WIDE_PAD);
        }
    }
}

fn canvas_to_string(canvas: &Canvas) -> String {
    if canvas.width() == 0 {
        return String::new();
    }
    let mut lines = Vec::with_capacity(canvas.height() as usize);
    for row in 0..canvas.height() {
        let mut cells = Vec::with_capacity(canvas.width() as usize);
        for column in 0..canvas.width() {
            let Some(cell) = canvas.get(column, row) else {
                continue;
            };
            if cell.is_wide_pad() {
                continue;
            }
            cells.push(cell.as_str());
        }
        while cells.last().is_some_and(|text| *text == " ") {
            cells.pop();
        }
        lines.push(cells.concat());
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

fn data_count(chart: &XyChart) -> i32 {
    if let Some(categories) = &chart.x_axis.categories {
        return categories.len() as i32;
    }
    chart
        .series
        .iter()
        .find(|series| !series.data.is_empty())
        .map_or(0, |series| series.data.len() as i32)
}

#[allow(
    clippy::suboptimal_flops,
    reason = "evaluation order fixed by the reference renderer"
)]
fn category_labels(chart: &XyChart, count: i32) -> Vec<String> {
    if let Some(categories) = &chart.x_axis.categories {
        return categories.clone();
    }
    if let Some(range) = chart.x_axis.range {
        let step = if count > 1 {
            (range.max - range.min) / f64::from(count - 1)
        } else {
            0.0
        };
        return (0..count)
            .map(|index| format_tick_value(range.min + step * f64::from(index)))
            .collect();
    }
    (0..count).map(|index| (index + 1).to_string()).collect()
}

#[allow(
    clippy::suboptimal_flops,
    clippy::while_float,
    reason = "evaluation order and loop bounds fixed by the reference renderer"
)]
fn nice_tick_values(minimum: f64, maximum: f64) -> Vec<f64> {
    let range = maximum - minimum;
    if range <= 0.0 {
        return vec![minimum];
    }
    let raw_interval = range / 6.0;
    let magnitude = 10_f64.powf(raw_interval.log10().floor());
    let residual = raw_interval / magnitude;
    let interval = if residual <= 1.5 {
        magnitude
    } else if residual <= 3.0 {
        2.0 * magnitude
    } else if residual <= 7.0 {
        5.0 * magnitude
    } else {
        10.0 * magnitude
    };
    let mut value = (minimum / interval).ceil() * interval;
    let mut ticks = Vec::new();
    while value <= maximum + interval * 0.001 {
        ticks.push((value * 1e10).round() / 1e10);
        // Past 2^53 an interval below the value's ULP no longer moves it; the
        // loop would grow `ticks` until memory ran out.
        let next = value + interval;
        if next <= value {
            break;
        }
        value = next;
    }
    ticks
}

fn format_tick_value(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 {
        js_number_to_string(value)
    } else {
        js_to_fixed(value, usize::from(value.abs() < 10.0))
    }
}

fn js_number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value == f64::INFINITY {
        return "Infinity".to_owned();
    }
    if value == f64::NEG_INFINITY {
        return "-Infinity".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    let rendered = value.to_string();
    let absolute = value.abs();
    if (1e-6..1e21).contains(&absolute) {
        return expand_exponent(&rendered);
    }
    to_scientific(&rendered)
}

fn expand_exponent(rendered: &str) -> String {
    let Some((mantissa, exponent)) = rendered.split_once(['e', 'E']) else {
        return rendered.to_owned();
    };
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let negative = mantissa.starts_with('-');
    let unsigned = mantissa.trim_start_matches('-');
    let point = unsigned.find('.').unwrap_or(unsigned.len()) as i32;
    let digits: String = unsigned
        .chars()
        .filter(|&character| character != '.')
        .collect();
    let new_point = point + exponent;
    let body = if new_point <= 0 {
        format!("0.{}{}", "0".repeat((-new_point) as usize), digits)
    } else if new_point as usize >= digits.len() {
        format!(
            "{}{}",
            digits,
            "0".repeat(new_point as usize - digits.len())
        )
    } else {
        format!(
            "{}.{}",
            &digits[..new_point as usize],
            &digits[new_point as usize..]
        )
    };
    if negative { format!("-{body}") } else { body }
}

fn to_scientific(rendered: &str) -> String {
    if let Some((mantissa, exponent)) = rendered.split_once(['e', 'E']) {
        let exponent: i32 = exponent.parse().unwrap_or(0);
        return format!(
            "{mantissa}e{}{exponent}",
            if exponent >= 0 { "+" } else { "" }
        );
    }
    let negative = rendered.starts_with('-');
    let unsigned = rendered.trim_start_matches('-');
    let point = unsigned.find('.').unwrap_or(unsigned.len());
    let digits: String = unsigned
        .chars()
        .filter(|&character| character != '.')
        .collect();
    let first = digits.find(|character| character != '0').unwrap_or(0);
    let exponent = point as i32 - first as i32 - 1;
    let significant = digits[first..].trim_end_matches('0');
    let mantissa = if significant.len() <= 1 {
        significant.to_owned()
    } else {
        format!("{}.{}", &significant[..1], &significant[1..])
    };
    format!(
        "{}{mantissa}e{}{exponent}",
        if negative { "-" } else { "" },
        if exponent >= 0 { "+" } else { "" }
    )
}

fn js_to_fixed(value: f64, digits: usize) -> String {
    if !value.is_finite() || value.abs() >= 1e21 {
        return js_number_to_string(value);
    }
    let negative = value < 0.0;
    let integer = exact_scaled_round(value.abs(), digits).map_or_else(
        || format!("{:.0}", (value.abs() * 10_f64.powi(digits as i32)).round()),
        |rounded| rounded.to_string(),
    );
    let body = if digits == 0 {
        integer
    } else if integer.len() <= digits {
        format!("0.{}{}", "0".repeat(digits - integer.len()), integer)
    } else {
        let split = integer.len() - digits;
        format!("{}.{}", &integer[..split], &integer[split..])
    };
    if negative { format!("-{body}") } else { body }
}

fn exact_scaled_round(value: f64, digits: usize) -> Option<u128> {
    let bits = value.to_bits();
    let exponent_bits = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1_u64 << 52) - 1);
    let (significand, binary_exponent) = if exponent_bits == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1_u64 << 52), exponent_bits - 1023 - 52)
    };
    let five_power = 5_u128.checked_pow(digits as u32)?;
    let numerator = u128::from(significand).checked_mul(five_power)?;
    let exponent = binary_exponent + digits as i32;
    if exponent >= 0 {
        return numerator.checked_shl(exponent as u32);
    }
    let shift = (-exponent) as u32;
    if shift > 128 {
        return Some(0);
    }
    if shift == 128 {
        return Some(u128::from(numerator >= (1_u128 << 127)));
    }
    let quotient = numerator >> shift;
    let remainder_mask = (1_u128 << shift) - 1;
    let remainder = numerator & remainder_mask;
    let half = 1_u128 << (shift - 1);
    Some(quotient + u128::from(remainder >= half))
}

fn js_round_i32(value: f64) -> i32 {
    (value + 0.5).floor() as i32
}

fn centered_start(total_width: i32, text: &str) -> i32 {
    (f64::from(total_width) / 2.0 - display_width(text) as f64 / 2.0).floor() as i32
}
