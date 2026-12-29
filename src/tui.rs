//! Live, read-only view of a guarded update (riders: ratatui + crossterm).
//!
//! Design rule: this renders `backups/guard-run.json` and the guard's log tail. It
//! never writes state and never talks to the updater, so a viewer crash cannot
//! strand an install, and it works over SSH on a droplet.

use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::{Backend, CrosstermBackend},
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
    Frame, Terminal,
};
use std::path::Path;
use std::time::Duration;

use crate::state::{self, RunState, Stage, StageState, UpdaterProgress};

// dark navy palette: midnight canvas, muted cyan/steel, lime/amber, no white or pink.
const BG: Color = Color::Rgb(5, 8, 13);
const SURFACE: Color = Color::Rgb(10, 14, 20);
const LINE: Color = Color::Rgb(24, 36, 48);
const CYAN: Color = Color::Rgb(34, 199, 216);
const GREEN: Color = Color::Rgb(127, 179, 74);
const AMBER: Color = Color::Rgb(201, 165, 72);
const RED: Color = Color::Rgb(217, 83, 63);
const TEXT: Color = Color::Rgb(168, 186, 200);
const MUT: Color = Color::Rgb(111, 132, 148);
const DIM: Color = Color::Rgb(63, 79, 92);

fn state_color(s: StageState) -> Color {
    match s {
        StageState::Done => GREEN,
        StageState::Active => CYAN,
        StageState::Failed => RED,
        StageState::Waiting => DIM,
    }
}

// The updater's own stage order, so the rail shows what is COMING as well as what
// is done. A receipt only lists stages it has reached; a name it does not know
// (a future Hermes version) is still appended, never dropped.
const UPDATER_STAGES: [&str; 6] = ["plan", "snapshot", "apply", "deps", "build", "restart"];

fn glyph(s: StageState) -> &'static str {
    match s {
        StageState::Done => "✓",
        StageState::Active => "▸",
        StageState::Failed => "✕",
        StageState::Waiting => "·",
    }
}

/// `1h02m` / `4m10s` / `12s` — the old footer printed raw seconds, so a 40-minute
/// update read as `2413s elapsed`.
fn human_secs(sec: i64) -> String {
    let s = sec.max(0);
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

fn updater_glyph(outcome: &str) -> &'static str {
    match outcome {
        "success" => "✓",
        "skipped" => "–",
        "failed" | "error" => "✕",
        _ => "·",
    }
}

fn updater_color(outcome: &str) -> Color {
    match outcome {
        "success" => GREEN,
        "skipped" => DIM,
        "failed" | "error" => RED,
        _ => DIM,
    }
}

/// A log line worth colouring as a problem. Token-matched, not substring-matched:
/// the old `contains("fail")` painted `failover completed` and
/// `no failures were recorded` amber.
fn line_is_bad(raw: &str) -> bool {
    let lower = raw.to_lowercase();
    if lower.contains("***") {
        return true;
    }
    let toks: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    for (i, t) in toks.iter().enumerate() {
        if !matches!(
            *t,
            "fail"
                | "failed"
                | "failure"
                | "failures"
                | "error"
                | "errors"
                | "warn"
                | "warning"
                | "warnings"
                | "warned"
                | "exception"
                | "fatal"
                | "critical"
        ) {
            continue;
        }
        // "no failures", "0 errors", "without any warnings" are not problems.
        let negated = toks[..i]
            .iter()
            .rev()
            .take(2)
            .any(|p| matches!(*p, "no" | "0" | "zero" | "without" | "not"));
        if !negated {
            return true;
        }
    }
    false
}

fn line_is_ok(raw: &str) -> bool {
    raw.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|t| matches!(t, "ok" | "pass" | "passed"))
}

/// How long a stage took (Done/Failed) or has been running (Active).
fn stage_duration(s: &Stage) -> Option<i64> {
    let started = s.started_at.as_deref()?;
    let a = state::elapsed_since(started);
    Some(match s.finished_at.as_deref() {
        Some(fin) => a - state::elapsed_since(fin),
        None => a,
    })
}

pub fn run(home: &Path) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let result = event_loop(&mut terminal, home);

    disable_raw_mode().ok();
    execute!(terminal.backend_mut(), LeaveAlternateScreen).ok();
    terminal.show_cursor().ok();
    result
}

fn event_loop<B: Backend>(terminal: &mut Terminal<B>, home: &Path) -> Result<()> {
    let mut seen_running = false;
    let mut last_exit: Option<i32> = None;
    loop {
        let st = RunState::read(home).ok();
        let log = st
            .as_ref()
            .map(|s| state::tail_log(&s.log_path, 500))
            .unwrap_or_default();
        let updater = state::newest_updater_progress(home);

        // Bell once, when a run we watched RUNNING finishes. Not on the first paint
        // of an already-finished run: that is history, not news.
        let exit = st.as_ref().and_then(|s| s.exit_code);
        if st.is_some() && exit.is_none() {
            seen_running = true;
        }
        if seen_running && exit.is_some() && last_exit.is_none() {
            use std::io::Write;
            let _ = write!(std::io::stdout(), "\x07");
            let _ = std::io::stdout().flush();
        }
        last_exit = exit;

        terminal.draw(|f| draw(f, st.as_ref(), &log, updater.as_ref()))?;

        if event::poll(Duration::from_millis(250))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press
                    && matches!(k.code, KeyCode::Char('q') | KeyCode::Esc)
                {
                    return Ok(());
                }
            }
        }
    }
}

fn draw(f: &mut Frame, st: Option<&RunState>, log: &[String], updater: Option<&UpdaterProgress>) {
    let area = f.area();
    if area.height < 13 || area.width < 50 {
        let msg = Paragraph::new(Line::from(Span::styled(
            "terminal too small - resize (q to quit)",
            Style::default().fg(AMBER),
        )));
        f.render_widget(msg, area);
        return;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(7),
            Constraint::Min(4),
            Constraint::Length(1),
        ])
        .split(area);

    draw_header(f, rows[0], st, updater);

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(38), Constraint::Min(20)])
        .split(rows[1]);

    draw_profiles(f, cols[0], st);
    draw_log(f, cols[1], st, log);
    draw_footer(f, rows[2], st, updater);
}

fn draw_header(
    f: &mut Frame,
    area: Rect,
    st: Option<&RunState>,
    updater: Option<&UpdaterProgress>,
) {
    let mut lines: Vec<Line> = Vec::new();

    let title = match st {
        Some(s) => format!(
            " MCPVOT // hermes-update-guard v{}  ·  run {}",
            s.version, s.run_id
        ),
        None => " MCPVOT // hermes-update-guard  ·  waiting for guard-run.json".to_string(),
    };
    lines.push(Line::from(Span::styled(
        title,
        Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
    )));

    // stage rail
    let mut rail: Vec<Span> = Vec::new();
    for (i, name) in state::STAGES.iter().enumerate() {
        let s = st
            .and_then(|s| s.stages.iter().find(|x| x.name == *name))
            .map(|x| x.state)
            .unwrap_or(StageState::Waiting);
        if i > 0 {
            rail.push(Span::styled(" > ", Style::default().fg(DIM)));
        }
        let label = format!(" {} {} ", glyph(s), name.to_uppercase());
        let style = if s == StageState::Active {
            Style::default()
                .fg(BG)
                .bg(state_color(s))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(state_color(s))
        };
        rail.push(Span::styled(label, style));
    }
    lines.push(Line::from(rail));

    // The UPDATER's own rail: the guard's five stages cannot see inside `update`,
    // so for 30-60 minutes the old view showed nothing but `update: active`.
    let mut urail: Vec<Span> = Vec::new();
    urail.push(Span::styled(" UPDATER ", Style::default().fg(MUT)));
    match updater {
        Some(u) => {
            for (i, name) in UPDATER_STAGES.iter().enumerate() {
                let outcome = u
                    .stages
                    .iter()
                    .find(|s| s.name == *name)
                    .map(|s| s.outcome.as_str())
                    .unwrap_or("pending");
                if i > 0 {
                    urail.push(Span::styled(" > ", Style::default().fg(DIM)));
                }
                urail.push(Span::styled(
                    format!(" {} {} ", updater_glyph(outcome), name.to_uppercase()),
                    Style::default().fg(updater_color(outcome)),
                ));
            }
            for s in u
                .stages
                .iter()
                .filter(|s| !UPDATER_STAGES.contains(&s.name.as_str()))
            {
                urail.push(Span::styled(" > ", Style::default().fg(DIM)));
                urail.push(Span::styled(
                    format!(" {} {} ", updater_glyph(&s.outcome), s.name.to_uppercase()),
                    Style::default().fg(updater_color(&s.outcome)),
                ));
            }
            urail.push(Span::styled(
                format!("   outcome={}", u.outcome),
                Style::default().fg(MUT),
            ));
        }
        None => urail.push(Span::styled(
            " no updater receipt yet",
            Style::default().fg(DIM),
        )),
    }
    lines.push(Line::from(urail));

    let hint = st
        .map(|s| {
            let elapsed = if let Some(fin) = &s.finished_at {
                state::elapsed_since(&s.started_at) - state::elapsed_since(fin)
            } else {
                state::elapsed_since(&s.started_at)
            };
            let state = if s.exit_code.is_some() {
                "finished"
            } else {
                "running"
            };
            format!(
                " {}  ·  {} elapsed  ·  pid {}{}",
                state,
                human_secs(elapsed),
                s.guard_pid,
                s.child_pid
                    .map(|p| format!("  ·  child {p}"))
                    .unwrap_or_default()
            )
        })
        .unwrap_or_else(|| " reading state...".to_string());
    lines.push(Line::from(Span::styled(hint, Style::default().fg(MUT))));

    // Where the minutes actually went, per stage.
    let times: Vec<String> = state::STAGES
        .iter()
        .map(|name| {
            let d = st
                .and_then(|s| s.stages.iter().find(|x| x.name == *name))
                .and_then(stage_duration)
                .map(human_secs)
                .unwrap_or_else(|| "–".to_string());
            format!("{name} {d}")
        })
        .collect();
    lines.push(Line::from(Span::styled(
        format!(" stage times: {}", times.join(" · ")),
        Style::default().fg(DIM),
    )));

    let p = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(LINE))
            .style(Style::default().bg(SURFACE)),
    );
    f.render_widget(p, area);
}

fn draw_profiles(f: &mut Frame, area: Rect, st: Option<&RunState>) {
    let mut lines: Vec<Line> = Vec::new();
    match st {
        Some(s) if !s.profiles.is_empty() => {
            for p in &s.profiles {
                let c = state_color(p.state);
                let name = format!(" {:<11}", p.name);
                let detail = if p.detail.is_empty() {
                    String::new()
                } else {
                    format!(" {}", p.detail)
                };
                lines.push(Line::from(vec![
                    Span::styled(glyph(p.state), Style::default().fg(c)),
                    Span::styled(name, Style::default().fg(TEXT)),
                    Span::styled(detail, Style::default().fg(MUT)),
                ]));
            }
        }
        _ => lines.push(Line::from(Span::styled(
            " no profiles yet",
            Style::default().fg(DIM),
        ))),
    }

    if let Some(s) = st {
        if !s.blockers.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " BLOCKERS",
                Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
            )));
            for b in &s.blockers {
                lines.push(Line::from(Span::styled(
                    format!(" ! {}", truncate(b, 34)),
                    Style::default().fg(AMBER),
                )));
            }
        }
        if !s.warnings.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " WARNINGS",
                Style::default().fg(MUT).add_modifier(Modifier::BOLD),
            )));
            for w in s.warnings.iter().take(4) {
                lines.push(Line::from(Span::styled(
                    format!(" - {}", truncate(w, 34)),
                    Style::default().fg(MUT),
                )));
            }
        }
    }

    let p = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(LINE))
                .title(Span::styled(" PROFILES ", Style::default().fg(MUT)))
                .style(Style::default().bg(SURFACE)),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(p, area);
}

fn draw_log(f: &mut Frame, area: Rect, st: Option<&RunState>, log: &[String]) {
    let inner_h = area.height.saturating_sub(2) as usize;
    let inner_w = area.width.saturating_sub(2) as usize;

    let mut lines: Vec<Line> = Vec::new();
    if log.is_empty() {
        let msg = st
            .map(|s| format!("no log yet - the guard writes {}", s.log_path))
            .unwrap_or_else(|| "waiting for a run".to_string());
        lines.push(Line::from(Span::styled(
            truncate(&msg, inner_w),
            Style::default().fg(DIM),
        )));
    } else {
        let start = log.len().saturating_sub(inner_h);
        for raw in &log[start..] {
            let color = if line_is_bad(raw) {
                AMBER
            } else if line_is_ok(raw) {
                GREEN
            } else {
                MUT
            };
            lines.push(Line::from(Span::styled(
                truncate(raw, inner_w),
                Style::default().fg(color),
            )));
        }
    }

    let p = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(LINE))
            .title(Span::styled(" LIVE LOG ", Style::default().fg(MUT)))
            .style(Style::default().bg(SURFACE)),
    );
    f.render_widget(p, area);
}

fn draw_footer(
    f: &mut Frame,
    area: Rect,
    st: Option<&RunState>,
    updater: Option<&UpdaterProgress>,
) {
    let verdict = match st.and_then(|s| s.exit_code) {
        Some(0) => Span::styled(
            "  PASS  ",
            Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
        ),
        Some(c) => Span::styled(
            format!("  FAIL (exit {c})  "),
            Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
        ),
        None => Span::styled("  RUNNING  ", Style::default().fg(CYAN)),
    };
    let up = updater
        .map(|u| format!("  ·  updater {} ", u.outcome))
        .unwrap_or_default();
    let line = Line::from(vec![
        verdict,
        Span::styled(up, Style::default().fg(MUT)),
        Span::styled(
            "  q / esc  quit   ·   read-only: this view cannot alter the update",
            Style::default().fg(DIM),
        ),
    ]);
    f.render_widget(Paragraph::new(line), area);
}

fn truncate(s: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Non-interactive snapshot, for scripts/CI and for `watch` without a terminal.
pub fn snapshot(home: &Path) -> Result<()> {
    let s = RunState::read(home)?;
    println!("run {}  v{}  started {}", s.run_id, s.version, s.started_at);
    let rail: Vec<String> = s
        .stages
        .iter()
        .map(|x| format!("{:?}:{}", x.state, x.name))
        .collect();
    println!("stages: {}", rail.join("  "));
    let times: Vec<String> = s
        .stages
        .iter()
        .map(|x| {
            format!(
                "{} {}",
                x.name,
                stage_duration(x)
                    .map(human_secs)
                    .unwrap_or_else(|| "-".into())
            )
        })
        .collect();
    println!("stage times: {}", times.join("  "));
    if let Some(u) = state::newest_updater_progress(home) {
        println!(
            "updater: {} outcome={} pid={} stages=[{}]",
            u.file,
            u.outcome,
            u.pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string()),
            u.stages
                .iter()
                .map(|x| format!("{}:{}", x.name, x.outcome))
                .collect::<Vec<_>>()
                .join(" ")
        );
    } else {
        println!("updater: (no receipt yet)");
    }
    for p in &s.profiles {
        println!("  {:<12} {:?}  {}", p.name, p.state, p.detail);
    }
    for b in &s.blockers {
        println!("  ! {}", b);
    }
    match s.exit_code {
        Some(c) => println!("exit: {}", c),
        None => println!("exit: (running)"),
    }
    let log = state::tail_log(&s.log_path, 20);
    if !log.is_empty() {
        println!("--- last {} log lines ---", log.len());
        for l in log {
            println!("{}", l);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_secs_reads_like_a_duration() {
        assert_eq!(human_secs(12), "12s");
        assert_eq!(human_secs(250), "4m10s");
        assert_eq!(human_secs(2413), "40m13s");
        assert_eq!(human_secs(3725), "1h02m");
        assert_eq!(human_secs(-5), "0s");
    }

    /// The old `contains("fail")` painted `failover completed` and
    /// `no failures were recorded` amber.
    #[test]
    fn log_colouring_is_token_based_not_substring_based() {
        assert!(line_is_bad("2026-12-12 12:00:00 ERROR gateway.run: boom"));
        assert!(line_is_bad("  FAIL 2 check(s)"));
        assert!(line_is_bad("*** retrying"));
        assert!(line_is_bad("WARNING hermes_startup_watchdog: slow"));
        assert!(line_is_bad("gateway was warned about a slow boot"));
        assert!(
            !line_is_bad("no failures were recorded and no errors remain"),
            "prose that merely contains the word must not read as a problem"
        );
        assert!(
            !line_is_bad("failover completed in 2s"),
            "a word that merely CONTAINS fail is not a failure"
        );
        assert!(line_is_ok("  ok   default integrity=ok"));
        assert!(line_is_ok("VERIFY: PASS"));
        assert!(!line_is_ok("broken token"));
    }

    #[test]
    fn updater_glyphs_cover_every_outcome_the_receipts_write() {
        assert_eq!(updater_glyph("success"), "✓");
        assert_eq!(updater_glyph("skipped"), "–");
        assert_eq!(updater_glyph("failed"), "✕");
        assert_eq!(updater_glyph("pending"), "·");
        assert_eq!(updater_color("success"), GREEN);
        assert_eq!(updater_color("pending"), DIM);
    }
}
