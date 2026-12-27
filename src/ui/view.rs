//! Drawing. Reads the [`App`], and changes nothing but how far it is scrolled.
//!
//! Text from outside (titles, commands, paths) goes through [`printable`], and its
//! length is counted in cells of the terminal, not in characters.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};

use super::app::{App, CleanedRow, Modal, Row, Tab};
use super::charts;
use super::model::{Group, Item};
use crate::assess::Verdict;
use crate::cleanups::FAILED;
use crate::config::Mode;
use crate::os::format_duration;
use crate::stats::Stats;
use crate::text::{fit, format_bytes, hide_secrets, printable, tilde};

/// A title between other things on one line. A long one is cut, so that what
/// stands after it stays in view.
fn titled(
    mut before: Vec<Span<'static>>,
    title: &str,
    after: Vec<Span<'static>>,
    width: usize,
) -> Line<'static> {
    const LEAST: usize = 20;
    let others: usize = before.iter().chain(&after).map(Span::width).sum();
    let room = width.saturating_sub(others).max(LEAST);
    before.push(fit(&printable(title), room).bold());
    before.extend(after);
    Line::from(before)
}

pub fn draw(f: &mut Frame, app: &App) {
    let [head, body, detail, foot] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(3),
        Constraint::Length(5),
        Constraint::Length(2),
    ])
    .areas(f.area());
    f.render_widget(header(app), head);
    match app.tab {
        Tab::Resources => resources(f, app, body),
        // These show everything in the list itself.
        Tab::Cleaned => cleaned(f, app, body.union(detail)),
        Tab::Trash => trash(f, app, body.union(detail)),
        Tab::Stats => stats(f, app, body.union(detail)),
    }
    if app.tab == Tab::Resources {
        f.render_widget(
            Paragraph::new(details(app, detail.width.saturating_sub(2) as usize))
                .wrap(Wrap { trim: false })
                .block(Block::bordered().border_style(Style::new().dim())),
            detail,
        );
    }
    let charts = fits_charts(body.union(detail)) && app.facts.stats.since.is_some();
    f.render_widget(footer(app, charts, foot.width.into()), foot);
    if let Some(modal) = &app.modal {
        draw_modal(f, modal);
    }
}

fn header(app: &App) -> Text<'static> {
    let facts = &app.facts;
    let mode = match facts.mode {
        Mode::Auto => "auto".green(),
        Mode::DryRun => "dry-run (only reports)".yellow(),
    };
    let timer = match facts.timer {
        Some(true) => "timer on".green(),
        Some(false) => "timer off".yellow(),
        None => "".into(),
    };
    let last = match &facts.last_pass {
        Some(ago) => format!("last pass {ago} ago"),
        None => "no pass in 7 days".into(),
    };
    let count = |v: Verdict| -> usize { app.groups.iter().map(|g| g.count(v)).sum() };
    let mut second = vec![
        Span::styled(
            format!("{} to clean", count(Verdict::Reap)),
            verdict_style(Verdict::Reap),
        ),
        "  ".into(),
        Span::styled(
            format!("{} to look at", count(Verdict::Report)),
            verdict_style(Verdict::Report),
        ),
        format!(
            "  {} kept in {} sessions",
            count(Verdict::Keep),
            app.groups.len()
        )
        .into(),
    ];
    if !app.seen {
        second = vec!["looking at the machine…".dim()];
    } else if app.disk_failed {
        second.push("  build output not measured".yellow());
    } else if !app.disk_known {
        second.push("  measuring build output…".dim());
    }
    if !app.docker_available() && app.seen {
        second.push("  docker not available".yellow());
    }
    if let Some(p) = app.problems().first() {
        second.push(format!("  ! {}", printable(p)).red());
    }
    Text::from(vec![
        Line::from(vec![
            "ghostsweep  ".bold(),
            mode,
            "  ".into(),
            timer,
            "  ".into(),
            last.dim(),
        ]),
        Line::from(second),
    ])
}

fn verdict_style(v: Verdict) -> Style {
    match v {
        Verdict::Reap => Style::new().fg(Color::Red),
        Verdict::Report => Style::new().fg(Color::Yellow),
        Verdict::Keep => Style::new(),
    }
}

fn list(f: &mut Frame, title: &'static str, items: Vec<ListItem>, selected: usize, area: Rect) {
    let mut state = ListState::default().with_selected((!items.is_empty()).then_some(selected));
    let list = List::new(items)
        .block(Block::bordered().title(title))
        .highlight_style(
            // One colour over the whole line, whatever its parts have.
            Style::new()
                .fg(Color::White)
                .bg(Color::Blue)
                .remove_modifier(Modifier::DIM),
        );
    f.render_stateful_widget(list, area, &mut state);
}

fn resources(f: &mut Frame, app: &App, area: Rect) {
    let width = area.width.saturating_sub(2) as usize;
    let items = app
        .rows()
        .into_iter()
        .map(|row| match row {
            Row::Group(g) => {
                let group = &app.groups[g];
                group_line(group, app.expanded.contains(&group.owner), width)
            }
            Row::Item(g, i) => item_line(&app.groups[g].items[i], width),
        })
        .collect();
    list(f, " Resources ", items, app.selected, area);
}

fn group_line(g: &Group, open: bool, width: usize) -> ListItem<'static> {
    let dot = if g.count(Verdict::Reap) > 0 {
        "● ".red()
    } else if g.count(Verdict::Report) > 0 {
        "● ".yellow()
    } else if g.state.as_ref().is_some_and(|s| s.is_live()) {
        "● ".green()
    } else {
        "● ".dim()
    };
    let state = g.state_text.replace("idle, idle", "idle");
    ListItem::new(titled(
        vec![if open { "▾ " } else { "▸ " }.into(), dot],
        &g.title,
        vec![
            format!("  {}", printable(&state)).dim(),
            format!("  {}", g.contents()).into(),
        ],
        width,
    ))
}

fn item_line(i: &Item, width: usize) -> ListItem<'static> {
    let tag = match i.verdict() {
        Verdict::Reap => "clean ",
        Verdict::Report => "look  ",
        Verdict::Keep => "      ",
    };
    let tag = Span::styled(format!("    {tag}"), verdict_style(i.verdict()));
    let what = format!("{:<10}{:>9}  ", i.kind(), i.measure()).dim();
    let room = width.saturating_sub(tag.width() + what.width());
    let name = fit(&printable(&i.name()), room).into();
    ListItem::new(Line::from(vec![tag, what, name]))
}

fn cleaned(f: &mut Frame, app: &App, area: Rect) {
    let mut area = area;
    if fits_charts(area) && app.facts.stats.all.disk > 0 {
        let [chart, rest] =
            Layout::vertical([Constraint::Length(8), Constraint::Min(3)]).areas(area);
        day_chart(f, &app.facts.stats, chart);
        area = rest;
    }
    let sections = &app.facts.cleaned;
    let width = area.width.saturating_sub(2) as usize;
    let items = app.cleaned_rows().into_iter().map(|row| {
        ListItem::new(match row {
            CleanedRow::Gap => Line::default(),
            CleanedRow::Section(s) => Line::from(vec![
                sections[s].name.clone().bold().cyan(),
                format!("  {}", sections[s].summary()).dim(),
            ]),
            CleanedRow::Session(s, r) => {
                let row = &sections[s].rows[r];
                let open = app.cleaned_open.contains(&row.key);
                let failed = match row.failures.len() {
                    0 => "".into(),
                    n => format!("! {n} failed  ").red(),
                };
                titled(
                    vec![
                        if open { "▾ " } else { "▸ " }.into(),
                        row.time().dim(),
                        format!("{:>8}  ", row.size()).green(),
                        failed,
                    ],
                    &row.title,
                    vec![format!("  {}", printable(&row.summary())).dim()],
                    width,
                )
            }
            CleanedRow::Detail(s, r, d) => {
                let (label, text) = &sections[s].rows[r].details()[d];
                let before = format!("{label:>15}  ").dim();
                let text = fit(&printable(text), width.saturating_sub(before.width()));
                let text = match label.as_str() {
                    FAILED => text.red(),
                    _ => text.into(),
                };
                Line::from(vec![before, text])
            }
        })
    });
    let items: Vec<_> = items.collect();
    let empty = items.is_empty() && app.seen;
    list(f, " Cleaned ", items, app.cleaned_selected, area);
    if empty {
        let inside = Block::bordered().inner(area).intersection(f.area());
        if !inside.is_empty() {
            f.render_widget("Nothing was cleaned in the last 30 days.", inside);
        }
    }
}

fn trash(f: &mut Frame, app: &App, area: Rect) {
    let width = area.width.saturating_sub(2) as usize;
    let items: Vec<_> = (app.facts.trash.iter())
        .map(|i| {
            let left = format_duration(i.time_left(app.facts.trash_for));
            let before = vec![
                format!("{:>8}  ", format_bytes(i.bytes)).green(),
                format!("{left:>8} left  ").dim(),
            ];
            // The end of the path says what it is, so that part comes first.
            let base = i.worktree.parent().unwrap_or(&i.worktree);
            let name = i.path.strip_prefix(base).unwrap_or(&i.path);
            let base = tilde(&base.display().to_string());
            let after = vec![format!("  in {}", printable(&base)).dim()];
            ListItem::new(titled(before, &name.display().to_string(), after, width))
        })
        .collect();
    let empty = items.is_empty() && app.seen;
    list(f, " Trash ", items, app.trash_selected, area);
    if empty {
        let inside = Block::bordered().inner(area).intersection(f.area());
        if !inside.is_empty() {
            f.render_widget("No deleted build output to bring back.", inside);
        }
    }
}

fn chart_block(title: &'static str) -> Block<'static> {
    Block::bordered()
        .title(title)
        .border_style(Style::new().add_modifier(Modifier::DIM))
}

/// Below this the charts would be crushed; the same numbers are shown as text.
fn fits_charts(area: Rect) -> bool {
    area.width >= 70 && area.height >= 19
}

fn day_chart(f: &mut Frame, stats: &Stats, area: Rect) {
    const TITLE: &str = " Disk freed per day ";
    let room = (area.width as usize).saturating_sub(TITLE.len() + 2);
    let legend = Line::from(charts::legend(stats, room)).right_aligned();
    let block = chart_block(TITLE).title(legend);
    let inside = block.inner(area);
    let lines = charts::days(stats, inside.width, inside.height);
    f.render_widget(Paragraph::new(lines).centered().block(block), area);
}

fn stats(f: &mut Frame, app: &App, area: Rect) {
    let stats = &app.facts.stats;
    if !fits_charts(area) || stats.since.is_none() {
        return stats_text(f, app, area);
    }
    app.stats_scroll.set(0);
    let table = stats.table();
    let low = (table.len() as u16 + 3).min(area.height - 9);
    let [top, bottom] = Layout::vertical([Constraint::Min(9), Constraint::Length(low)]).areas(area);
    day_chart(f, stats, top);

    let [left, right] =
        Layout::horizontal([Constraint::Length(48), Constraint::Min(20)]).areas(bottom);
    let mut lines = vec![Line::from(
        format!(
            "{:<14}{:>10}{:>10}{:>10}",
            "", "today", "7 days", "all time"
        )
        .dim(),
    )];
    lines.extend(table.into_iter().map(|(name, [a, b, c])| {
        let style = match name {
            "failed" => Style::new().fg(Color::Red),
            "disk freed" => Style::new().add_modifier(Modifier::BOLD),
            _ => Style::new(),
        };
        Line::from(format!("{name:<14}{a:>10}{b:>10}{c:>10}")).style(style)
    }));
    f.render_widget(
        Paragraph::new(lines).block(chart_block(" What was cleaned ")),
        left,
    );
    let block = chart_block(" Disk freed by project ");
    let inside = block.inner(right);
    f.render_widget(
        Paragraph::new(charts::projects(stats, inside.width, inside.height)).block(block),
        right,
    );
}

fn stats_text(f: &mut Frame, app: &App, area: Rect) {
    let lines = app.facts.stats.lines();
    // Scrolling stops when the last line is in view.
    let hidden = lines
        .len()
        .saturating_sub(area.height.saturating_sub(2) as usize);
    let first = app.stats_scroll.get().min(hidden);
    app.stats_scroll.set(first);
    let text: Vec<Line> = lines.iter().map(|l| Line::from(printable(l))).collect();
    f.render_widget(
        Paragraph::new(text)
            .scroll((first as u16, 0))
            .block(Block::bordered().title(" Statistics ")),
        area,
    );
}

/// Three lines of at most `width` cells; a reason or a command may take more than one.
fn details(app: &App, width: usize) -> Text<'static> {
    let lines = match app.tab {
        Tab::Cleaned | Tab::Trash | Tab::Stats => vec![],
        Tab::Resources => match app.selected_row() {
            None => vec![],
            Some(Row::Group(g)) => {
                let g = &app.groups[g];
                let cwd = g.cwd.as_ref().map(|c| tilde(&c.display().to_string()));
                vec![
                    Line::from(fit(&printable(&g.owner), width)),
                    Line::from(fit(&printable(&cwd.unwrap_or_default()), width).dim()),
                    Line::from(format!(
                        "{} to clean, {} to look at, {} kept",
                        g.count(Verdict::Reap),
                        g.count(Verdict::Report),
                        g.count(Verdict::Keep)
                    )),
                ]
            }
            Some(Row::Item(g, i)) => {
                let item = &app.groups[g].items[i];
                let what = match item {
                    Item::Process(p) => tilde(&hide_secrets(&p.command)),
                    _ => item.name(),
                };
                vec![
                    Line::from(vec![
                        item.rule().name().bold(),
                        fit(&format!("  {}", printable(item.reason())), width * 2).into(),
                    ]),
                    Line::from(
                        fit(&printable(&format!("{}  {what}", item.key())), width * 3).dim(),
                    ),
                ]
            }
        },
    };
    Text::from(lines)
}

fn footer(app: &App, charts: bool, width: usize) -> Text<'static> {
    let status = match app.busy {
        Some(what) => format!("{what}…").yellow(),
        None => printable(&app.message).into_owned().cyan(),
    };
    let keys = match app.tab {
        Tab::Resources => {
            "↑↓ move  enter open  x stop  a add exception  c clean now  m mode  tab cleaned  r refresh  q quit"
        }
        Tab::Cleaned => "↑↓ move  enter details  tab trash  c clean now  r refresh  q quit",
        Tab::Trash => "↑↓ move  enter bring back  tab statistics  c clean now  r refresh  q quit",
        // Everything is on one screen, nothing scrolls.
        Tab::Stats if charts => "c clean now  m mode  tab resources  r refresh  q quit",
        Tab::Stats => "↑↓ scroll  c clean now  m mode  tab resources  r refresh  q quit",
    };
    // In a narrow window the keys before the last give way: how to leave stays.
    let mut keys: Vec<&str> = keys.split("  ").collect();
    while keys.len() > 2 && Line::from(keys.join("  ")).width() > width {
        keys.remove(keys.len() - 2);
    }
    Text::from(vec![Line::from(status), Line::from(keys.join("  ").dim())])
}

/// How many lines `line` may take: word wrap can need one more than the width says.
fn wrapped(line: &Line, width: usize) -> usize {
    match line.width().div_ceil(width) {
        0 | 1 => 1,
        n => n + 1,
    }
}

/// What was typed, cut into lines of `width` cells. Of more than `most` lines
/// the last ones are shown, because the cursor is at the end.
fn typed(value: &str, width: usize, most: usize) -> Vec<Line<'static>> {
    let text = format!("{}▏", printable(value));
    let mut rows = vec![String::new()];
    let mut used = 0;
    for g in Span::raw(&text).styled_graphemes(Style::new()) {
        let cells = Span::raw(g.symbol).width();
        if used + cells > width {
            rows.push(String::new());
            used = 0;
        }
        used += cells;
        rows.last_mut().expect("never empty").push_str(g.symbol);
    }
    let hidden = rows.len().saturating_sub(most);
    let mut rows = rows.split_off(hidden);
    if hidden > 0 {
        let first = Span::raw(&rows[0]);
        let rest = first.styled_graphemes(Style::new()).skip(1);
        rows[0] = std::iter::once("…").chain(rest.map(|g| g.symbol)).collect();
    }
    rows.into_iter().map(|r| Line::from(r.bold())).collect()
}

fn draw_modal(f: &mut Frame, modal: &Modal) {
    let area = f.area();
    let width = area.width.saturating_sub(4).min(100);
    let inner = width.saturating_sub(2).max(1) as usize;
    let (title, lines, hint) = match modal {
        Modal::Confirm { lines, .. } => {
            let line = |l: &String| {
                let text = printable(l);
                Line::from(match l.starts_with("  ") {
                    // One of a list: a line each, so that all of them are seen.
                    true => fit(&text, inner),
                    false => text.into_owned(),
                })
            };
            (
                " Confirm ",
                lines.iter().map(line).collect(),
                "y yes   any other key cancels",
            )
        }
        Modal::Input {
            exception, problem, ..
        } => {
            let hint = "enter save   ctrl-u clear   esc cancel";
            let what = Line::from(match exception.key {
                "process" => {
                    "Never touch processes whose command contains (shorten it to the stable part):"
                }
                _ => "Never touch:",
            });
            let mut after = vec![Line::from(
                format!("saved to allow.{} in config.toml", exception.key).dim(),
            )];
            after.extend(problem.map(|p| Line::from(p.red())));
            // Two borders and the gap above the keys.
            let others = 3 + [&what, &Line::from(hint)]
                .into_iter()
                .chain(&after)
                .map(|l| wrapped(l, inner))
                .sum::<usize>();
            let most = (area.height as usize).saturating_sub(others).max(1);
            let mut lines = vec![what];
            lines.extend(typed(&exception.value, inner, most));
            lines.extend(after);
            (" Add exception ", lines, hint)
        }
    };
    let lines: Vec<Line> = lines;
    let hint = Line::from(hint.dim());
    let keys = wrapped(&hint, inner);
    let body: usize = lines.iter().map(|l| wrapped(l, inner)).sum();
    let height = (body + keys + 3).min(area.height as usize) as u16;
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let block = Block::bordered().title(title);
    // The keys have a place of their own: whatever is asked, they stay in view.
    let [body, foot] = Layout::vertical([Constraint::Min(0), Constraint::Length(keys as u16)])
        .areas(block.inner(popup));
    f.render_widget(Clear, popup);
    f.render_widget(block, popup);
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
    f.render_widget(Paragraph::new(hint).wrap(Wrap { trim: false }), foot);
}
