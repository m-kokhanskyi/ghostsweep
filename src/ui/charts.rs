//! Charts made of block characters, as lines of text. Eighths of a block give
//! eight steps per character cell.

use chrono::{Datelike, NaiveDate};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};

use crate::stats::Stats;
use crate::text::{fit, format_bytes, printable};

const UP: [&str; 9] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
const RIGHT: [&str; 9] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉", "█"];

/// Projects in the order of [`Stats::projects`]; the rest share the last colour.
const COLORS: [Color; 4] = [Color::Blue, Color::Magenta, Color::Cyan, Color::Yellow];
const OTHERS: Color = Color::DarkGray;

fn color(project: usize) -> Color {
    COLORS.get(project).copied().unwrap_or(OTHERS)
}

/// `24G`, `5.1M`: at most four characters up to 999 TB.
fn compact(bytes: u64) -> String {
    let text = format_bytes(bytes);
    let (number, unit) = text.split_once(' ').unwrap_or((&text, ""));
    format!("{number}{}", unit.chars().next().unwrap_or(' '))
}

/// Which colour names which project: `■ app  ■ site  ■ others`. Where the names
/// do not fit in `width`, the long ones are cut.
pub fn legend(stats: &Stats, width: usize) -> Vec<Span<'static>> {
    let names: Vec<_> = stats.projects.iter().take(COLORS.len()).collect();
    let names: Vec<_> = names.iter().map(|(name, _)| printable(name)).collect();
    let others = stats.projects.len() > COLORS.len();
    let room = width.saturating_sub(names.len() * 4 + if others { 10 } else { 0 });
    let all: usize = names.iter().map(|n| Span::raw(&**n).width()).sum();
    let most = match all <= room {
        true => room,
        false => room / names.len(),
    };
    let mut out = Vec::new();
    for (i, name) in names.iter().enumerate() {
        out.push(Span::styled("■ ", Style::new().fg(color(i))));
        out.push(format!("{}  ", fit(name, most)).into());
    }
    if others {
        out.push(Span::styled("■ ", Style::new().fg(OTHERS)));
        out.push("others  ".into());
    }
    out
}

/// Disk freed per day, one column a day, stacked by project. The last line has
/// the dates; the amount stands on top of each column. When not all days fit,
/// the latest do.
pub fn days(stats: &Stats, width: u16, height: u16) -> Vec<Line<'static>> {
    let (width, rows) = (width as usize, (height as usize).saturating_sub(2));
    if width < 6 || rows == 0 || stats.days.is_empty() {
        return Vec::new();
    }
    // A slot is a column and its gap; the amount and the date are up to 6 wide.
    let slot = (width / stats.days.len()).clamp(6, 10);
    let bar = slot - 2;
    let first = stats.days.len().saturating_sub(width / slot);
    let shown = &stats.days[first..];
    let most = shown.iter().map(|(_, t)| t.disk).max().unwrap_or(0).max(1);

    // Heights in eighths, as the boundaries between the projects of a column.
    let full = rows * 8;
    let columns: Vec<Vec<(usize, Color)>> = stats.project_days[first..]
        .iter()
        .map(|parts| {
            let total: u64 = parts.iter().sum();
            let mut sum = 0;
            let mut out = Vec::new();
            for (i, bytes) in parts.iter().enumerate().filter(|(_, b)| **b > 0) {
                sum += bytes;
                let mut top = (sum as f64 / most as f64 * full as f64).round() as usize;
                if sum == total {
                    top = top.max(1); // something is never drawn as nothing
                }
                out.push((top, color(i)));
            }
            out
        })
        .collect();

    let mut lines = Vec::new();
    // One row more than the columns need: the amount above the highest one.
    for row in (0..=rows).rev() {
        let mut spans = Vec::new();
        for (column, (_, totals)) in columns.iter().zip(shown) {
            let top = column.last().map_or(0, |c| c.0);
            let text = if row == top.div_ceil(8) && totals.disk > 0 {
                Span::from(format!("{:^bar$}", compact(totals.disk)))
            } else {
                cell(column, row).content_repeat(bar)
            };
            spans.push(text);
            spans.push(" ".repeat(slot - bar).into());
        }
        lines.push(Line::from(spans));
    }
    let today = shown.len() - 1;
    let dates = shown.iter().enumerate().map(|(i, (date, _))| {
        let text = format!("{:^bar$}", date_label(*date, i == 0, bar));
        let gap = " ".repeat(slot - bar);
        match i == today {
            true => format!("{text}{gap}").bold(),
            false => format!("{text}{gap}").dim(),
        }
    });
    lines.push(Line::from(dates.collect::<Vec<_>>()));
    lines
}

/// `23 Dec` where it fits, else the day, with the month where it begins.
fn date_label(date: NaiveDate, first: bool, width: usize) -> String {
    if width >= 6 {
        date.format("%-d %b").to_string()
    } else if first || date.day() == 1 {
        date.format("%-d/%-m").to_string()
    } else {
        date.format("%-d").to_string()
    }
}

struct Cell(&'static str, Style);

impl Cell {
    fn content_repeat(self, n: usize) -> Span<'static> {
        Span::styled(self.0.repeat(n), self.1)
    }
}

/// The part of a column in character row `row`, counted from the bottom.
/// `column` has the top of each project's part. A cell can show one boundary:
/// the part below it is drawn, the one above is the background.
fn cell(column: &[(usize, Color)], row: usize) -> Cell {
    let (from, to) = (row * 8, row * 8 + 8);
    let Some(i) = column.iter().position(|(top, _)| *top > from) else {
        return Cell(" ", Style::new());
    };
    let (top, color) = column[i];
    if top >= to {
        // The background also fills the space some terminals leave between lines.
        return Cell(" ", Style::new().bg(color));
    }
    let style = Style::new().fg(color);
    Cell(
        UP[top - from],
        match column.get(i + 1) {
            Some((_, above)) => style.bg(*above),
            None => style,
        },
    )
}

/// Disk freed per project: name, bar, amount and share. Where a bar beside the
/// name would be too short to compare, it goes on a line of its own.
pub fn projects(stats: &Stats, width: u16, height: u16) -> Vec<Line<'static>> {
    const AMOUNT: usize = 14; // `  1.1 GB  100%`
    let (width, height) = (width as usize, height as usize);
    let longest = width.saturating_sub(AMOUNT).min(20);
    let names: Vec<_> = stats
        .projects
        .iter()
        .map(|p| fit(&printable(&p.0), longest))
        .collect();
    let wide = |name: &String| Span::raw(name).width();
    let name_width = names.iter().map(wide).max().unwrap_or(0);
    let beside = width.saturating_sub(name_width + 2 + AMOUNT);
    let own_line = beside < 12;
    let (room, fit) = match own_line {
        true => (width, height / 2),
        false => (beside, height),
    };
    let shown = &stats.projects[..stats.projects.len().min(fit)];
    let all: u64 = stats.projects.iter().map(|p| p.1).sum();
    let most = shown.first().map_or(1, |p| p.1.max(1));
    let mut lines = Vec::new();
    for (i, ((_, bytes), name)) in shown.iter().zip(&names).enumerate() {
        let eighths = (*bytes as f64 / most as f64 * (room * 8) as f64).round() as usize;
        let bar = UP[8].repeat(eighths / 8) + RIGHT[eighths % 8];
        let bar = Span::styled(bar, Style::new().fg(color(i)));
        let share = (*bytes as f64 / all.max(1) as f64 * 100.0).round();
        let name = Span::from(name.clone() + &" ".repeat(name_width - wide(name)));
        let amount = format!("  {}", format_bytes(*bytes)).bold();
        let share = format!("  {share}%").dim();
        if own_line {
            lines.push(Line::from(vec![name, amount, share]));
            lines.push(Line::from(bar));
        } else {
            lines.push(Line::from(vec![name, "  ".into(), bar, amount, share]));
        }
    }
    lines
}
