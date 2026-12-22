//! Layer 1 Dioxus component tree for `spec-ai-tui-app`.
//!
//! Reads [`AppState`] + [`ViewportSize`] from Dioxus root context, constructs a declarative
//! [`ViewNode`] tree (`spec-ai-tui-bridge`), and delegates painting to Ratatui (`render_view`).

use crate::handlers;
use crate::models::{ActivityState, ChatRole, ToolActivity, format_duration, format_elapsed};
use crate::state::{AppState, PanelFocus};
use dioxus_core::Element;
use ratatui::layout::Constraint;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use spec_ai_tui::style::{
    Color as LegacyColor, Line as LegacyLine, MarkdownConfig, Modifier as LegacyModifier,
    Span as LegacySpan, Style as LegacyStyle, parse_markdown,
};
use spec_ai_tui_bridge::{
    ColumnNode, EditorBoxNode, RichPanelNode, SlashPopupItem, SlashPopupNode, StatusItem,
    StatusLineNode, ViewNode, ansi_to_line, emit_view, use_bridge_state, use_viewport,
};

const JOBS_SHOWN: usize = 4;

/// Headless Dioxus root component: reads `AppState` and viewport size, emits a [`ViewNode`] tree.
pub fn tui_root() -> Element {
    let state_ref = use_bridge_state::<AppState>();
    let viewport = use_viewport();
    let view = {
        let mut state = state_ref.borrow_mut();
        build_view_clamped(&mut state, viewport.width, viewport.height)
    };
    emit_view(view)
}

fn build_view_clamped(state: &mut AppState, width: u16, height: u16) -> ViewNode {
    let mut view = build_view(state, width);
    if let ViewNode::Column(column) = &mut view {
        let fixed_height: u16 = column
            .constraints
            .iter()
            .skip(1)
            .map(|c| match c {
                Constraint::Length(n) => *n,
                _ => 0,
            })
            .sum();
        let chat_inner_height = height.saturating_sub(fixed_height).saturating_sub(2) as usize;
        if let Some(ViewNode::RichPanel(panel)) = column.children.first_mut() {
            let max_scroll = panel
                .lines
                .len()
                .saturating_sub(chat_inner_height)
                .min(u16::MAX as usize) as u16;
            state.scroll_offset = state.scroll_offset.min(max_scroll);
            panel.scroll_from_bottom = Some(state.scroll_offset);
        }
    }
    view
}

/// Pure function building the terminal-native [`ViewNode`] tree from [`AppState`] for `width`.
pub fn build_view(state: &AppState, width: u16) -> ViewNode {
    let mut children = Vec::with_capacity(6);
    let mut constraints = Vec::with_capacity(6);

    children.push(build_chat_node(state, width));
    constraints.push(Constraint::Min(1));

    if let Some(goal_lines) = &state.goal_panel {
        let goal_height = goal_lines.len().min(8) as u16 + 2;
        children.push(build_goal_node(goal_lines));
        constraints.push(Constraint::Length(goal_height));
    }

    if !state.jobs.is_empty() {
        let jobs_height = state.jobs.len().min(JOBS_SHOWN) as u16 + 2;
        children.push(build_jobs_node(state));
        constraints.push(Constraint::Length(jobs_height));
    }

    children.push(build_input_node(state));
    constraints.push(Constraint::Length(6));

    children.push(build_reasoning_node(state));
    constraints.push(Constraint::Length(3));

    children.push(build_status_node(state));
    constraints.push(Constraint::Length(1));

    ViewNode::Column(ColumnNode {
        children,
        constraints,
    })
}

fn build_goal_node(lines: &[String]) -> ViewNode {
    let styled_lines: Vec<Line<'static>> = lines
        .iter()
        .map(|l| Line::from(Span::styled(l.clone(), Style::default().fg(Color::White))))
        .collect();
    ViewNode::RichPanel(RichPanelNode {
        title: "Standing goal · /goal status · /goal pause · /goal resume".to_string(),
        border_style: Style::default().fg(Color::Cyan),
        lines: styled_lines,
        scroll_from_bottom: None,
        show_scrollbar: false,
    })
}

fn build_jobs_node(state: &AppState) -> ViewNode {
    let live = state.jobs.iter().filter(|j| !j.state.is_terminal()).count();
    let start = state.jobs.len().saturating_sub(JOBS_SHOWN);
    let lines: Vec<Line<'static>> = state.jobs[start..]
        .iter()
        .map(|job| {
            let color = match job.state {
                spec_ai_supervisor::JobState::Succeeded => Color::Green,
                spec_ai_supervisor::JobState::Running | spec_ai_supervisor::JobState::Starting => {
                    Color::Yellow
                },
                s if s.is_terminal() => Color::Red,
                _ => Color::White,
            };
            let text = format!(
                "{}  {:<7} {:<11} {:<24} {}",
                job.job_id,
                job.kind.as_str(),
                format!("{:?}", job.state),
                format!("{:?}", job.reason),
                job.label.as_deref().unwrap_or("")
            );
            Line::from(Span::styled(text, Style::default().fg(color)))
        })
        .collect();

    ViewNode::RichPanel(RichPanelNode {
        title: format!("Jobs · {live} live · /job <id> · /job-output <id> · /cancel-job <id>"),
        border_style: Style::default().fg(Color::DarkGray),
        lines,
        scroll_from_bottom: None,
        show_scrollbar: false,
    })
}

fn build_chat_node(state: &AppState, width: u16) -> ViewNode {
    let border_style = if state.focus == PanelFocus::Chat {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let title = match (&state.active_agent, &state.active_model) {
        (Some(agent), Some(model)) => format!("Conversation · Agent: {} · Model: {}", agent, model),
        (Some(agent), None) => format!("Conversation · Agent: {}", agent),
        (None, Some(model)) => format!("Conversation · Model: {}", model),
        (None, None) => "Conversation".to_string(),
    };

    let inner_width = width.saturating_sub(2);
    let content_width = inner_width.saturating_sub(1) as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();

    if inner_width > 0 {
        let md_config = MarkdownConfig::new()
            .max_width(content_width.saturating_sub(2))
            .wrap_prefix("  ");

        for (idx, message) in state.messages.iter().enumerate() {
            if let Some(activity) = &message.activity {
                lines.extend(activity_lines(
                    activity,
                    &message.timestamp,
                    state.activities_expanded,
                    content_width,
                ));
                lines.push(Line::default());
                continue;
            }

            let is_waiting = state.is_streaming_message(idx) && message.content.is_empty();
            let (style, label) = if is_waiting {
                (
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                    "Working".to_string(),
                )
            } else {
                role_style(&message.role)
            };

            lines.push(Line::from(vec![
                Span::styled(
                    format!("[{}] ", message.timestamp),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(label, style),
            ]));

            let parsed = parse_markdown(&message.content, &md_config);
            for md_line in parsed.lines {
                let mut spans = Vec::with_capacity(md_line.spans.len() + 1);
                spans.push(Span::raw("  "));
                spans.extend(md_line.spans.iter().map(to_ratatui_span));
                lines.push(Line::from(spans));
            }

            lines.push(Line::default());
        }
    }

    ViewNode::RichPanel(RichPanelNode {
        title,
        border_style,
        lines,
        scroll_from_bottom: Some(state.scroll_offset),
        show_scrollbar: true,
    })
}

fn activity_lines(
    activity: &ToolActivity,
    timestamp: &str,
    expanded: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let (symbol, label, color) = match activity.state {
        ActivityState::Running => ("▶", "running", Color::White),
        ActivityState::AwaitingApproval => ("▶", "awaiting approval", Color::Yellow),
        ActivityState::Denied => ("✗", "denied", Color::Red),
        ActivityState::Succeeded => ("✓", "succeeded", Color::Green),
        ActivityState::Failed => ("✗", "failed", Color::Red),
    };
    let mut lines = vec![Line::from(vec![
        Span::styled(
            format!("[{timestamp}] "),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            format!(
                "{symbol} {} · {label} {}",
                activity.tool_name,
                format_elapsed(activity.elapsed())
            ),
            Style::default().fg(color),
        ),
    ])];

    let chunk_width = width.saturating_sub(4).max(1);
    let mut append = |text: &str, color: Color| {
        if text.contains("\x1b[") {
            let parsed = ansi_to_line(text);
            let wrapped_rows = wrap_styled_spans(&parsed.spans, chunk_width);
            if wrapped_rows.is_empty() {
                lines.push(Line::from(Span::styled("  │ ", Style::default().fg(color))));
            } else {
                for row_spans in wrapped_rows {
                    let mut spans = Vec::with_capacity(row_spans.len() + 1);
                    spans.push(Span::styled("  │ ", Style::default().fg(color)));
                    spans.extend(row_spans);
                    lines.push(Line::from(spans));
                }
            }
            return;
        }
        let chars: Vec<char> = text.chars().collect();
        if chars.is_empty() {
            lines.push(Line::from(Span::styled("  │ ", Style::default().fg(color))));
            return;
        }
        for chunk in chars.chunks(chunk_width) {
            lines.push(Line::from(Span::styled(
                format!("  │ {}", chunk.iter().collect::<String>()),
                Style::default().fg(color),
            )));
        }
    };

    append(&activity.summary(), Color::White);
    if activity.state.is_finished() {
        let exit = activity
            .exit_code
            .map(|code| format!("exit {code}"))
            .unwrap_or_else(|| label.into());
        let error = if activity.state == ActivityState::Failed {
            activity
                .first_error_line()
                .map(|line| format!(" · {line}"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        append(
            &format!(
                "{symbol} {exit} · {}{error}",
                format_duration(activity.elapsed())
            ),
            color,
        );
    }
    if expanded {
        let mut arguments = activity.arguments.clone();
        cap_file_contents(&mut arguments);
        for line in serde_json::to_string_pretty(&arguments)
            .unwrap_or_default()
            .lines()
        {
            append(line, Color::DarkGray);
        }
    }
    let tail = if expanded {
        40
    } else if !activity.state.is_finished() {
        3
    } else {
        0
    };
    for line in activity
        .output
        .iter()
        .skip(activity.output.len().saturating_sub(tail))
    {
        let color = if line.stream == spec_ai_core::tools::ToolOutputStream::Stderr {
            Color::Red
        } else {
            Color::DarkGray
        };
        append(&line.text, color);
    }
    if expanded
        && activity.output.is_empty()
        && let Some(result) = activity.result.as_deref().or(activity.error.as_deref())
    {
        let output: Vec<_> = result.lines().collect();
        for line in output.iter().skip(output.len().saturating_sub(40)) {
            append(line, Color::DarkGray);
        }
    }
    lines
}

fn wrap_styled_spans(spans: &[Span<'static>], max_chars: usize) -> Vec<Vec<Span<'static>>> {
    let limit = max_chars.max(1);
    let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
    let mut current_row: Vec<Span<'static>> = Vec::new();
    let mut row_len = 0usize;

    for span in spans {
        let mut chunk = String::new();
        for ch in span.content.chars() {
            if row_len == limit {
                if !chunk.is_empty() {
                    current_row.push(Span::styled(std::mem::take(&mut chunk), span.style));
                }
                rows.push(std::mem::take(&mut current_row));
                row_len = 0;
            }
            chunk.push(ch);
            row_len += 1;
        }
        if !chunk.is_empty() {
            current_row.push(Span::styled(chunk, span.style));
        }
    }

    if !current_row.is_empty() {
        rows.push(current_row);
    }
    rows
}

fn cap_file_contents(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(fields) => {
            for (key, value) in fields {
                if key != "content" {
                    cap_file_contents(value);
                    continue;
                }
                let Some(text) = value.as_str() else {
                    continue;
                };
                let lines: Vec<_> = text.lines().collect();
                if lines.len() > 20 {
                    *value = serde_json::Value::String(format!(
                        "{}\n… (contents capped at 20 lines)",
                        lines[..20].join("\n")
                    ));
                }
            }
        },
        serde_json::Value::Array(items) => items.iter_mut().for_each(cap_file_contents),
        _ => {},
    }
}

fn build_input_node(state: &AppState) -> ViewNode {
    let border_style = if state.focus == PanelFocus::Input {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let help_text = if state.editor.show_slash_menu {
        "↑/↓: select | Enter: run"
    } else {
        "Ctrl+C: quit | Ctrl+L: clear | / commands | Alt+b/f: word nav"
    };

    let selection = if state.editor.has_selection() {
        Some((state.editor.selection.start(), state.editor.selection.end()))
    } else {
        None
    };

    let slash_popup = if state.editor.show_slash_menu {
        let filtered = handlers::slash_menu_commands(state);
        if filtered.is_empty() {
            None
        } else {
            Some(SlashPopupNode {
                items: filtered
                    .into_iter()
                    .map(|cmd| SlashPopupItem {
                        name: cmd.name,
                        description: cmd.description,
                    })
                    .collect(),
                selected: state.slash_menu.selected_index(),
                max_visible: 8,
            })
        }
    } else {
        None
    };

    ViewNode::EditorBox(EditorBoxNode {
        title: "Input".to_string(),
        border_style,
        help_text: help_text.to_string(),
        prompt_prefix: "▸ ".to_string(),
        placeholder: "Ask spec-ai or run /commands...".to_string(),
        text: state.editor.text.clone(),
        cursor_byte: state.editor.selection.cursor,
        selection,
        focused: state.editor.focused,
        slash_popup,
    })
}

fn build_reasoning_node(state: &AppState) -> ViewNode {
    let spinner_frames = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    let spinner = if state.busy {
        spinner_frames[(state.tick / 2) as usize % spinner_frames.len()]
    } else {
        '◇'
    };

    let entries: &[String] = if state.reasoning.is_empty() {
        &[]
    } else {
        &state.reasoning
    };

    let lines: Vec<Line<'static>> = if entries.is_empty() {
        vec![Line::from(Span::styled(
            format!("{spinner} Waiting for backend..."),
            Style::default().fg(Color::White),
        ))]
    } else {
        entries
            .iter()
            .enumerate()
            .map(|(idx, line)| {
                let prefix = if idx == 0 {
                    format!("{spinner} ")
                } else {
                    "  ".to_string()
                };
                Line::from(Span::styled(
                    format!("{prefix}{line}"),
                    Style::default().fg(Color::White),
                ))
            })
            .collect()
    };

    ViewNode::RichPanel(RichPanelNode {
        title: "Reasoning".to_string(),
        border_style: Style::default().fg(Color::DarkGray),
        lines,
        scroll_from_bottom: None,
        show_scrollbar: false,
    })
}

fn build_status_node(state: &AppState) -> ViewNode {
    let mut left = vec![StatusItem::new(format!(
        "Effort: {}",
        state
            .effort
            .map(|e| e.to_string())
            .unwrap_or_else(|| "default".into())
    ))];
    if state.plan_mode_active {
        left.push(StatusItem::styled(
            "PLAN MODE ACTIVE",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if state.yolo_mode_active {
        left.push(StatusItem::styled(
            "YOLO MODE ACTIVE",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }
    left.push(StatusItem::new(state.status_text()));
    if let Some(err) = &state.error {
        left.push(StatusItem::styled(
            format!("Error: {}", err),
            Style::default().fg(Color::Red),
        ));
    }

    let center = if state.busy {
        vec![StatusItem::styled(
            "Working",
            Style::default().fg(Color::Yellow),
        )]
    } else {
        vec![StatusItem::styled(
            "Idle",
            Style::default().fg(Color::Green),
        )]
    };

    let mut right = vec![
        StatusItem::new("Tab: scroll/chat"),
        StatusItem::new("Ctrl+O: details"),
        StatusItem::new("Ctrl+C: quit"),
    ];
    if let Some(model) = &state.active_model {
        right.insert(0, StatusItem::new(format!("Model: {}", model)));
    }
    if let Some(usage) = &state.token_usage {
        right.insert(
            0,
            StatusItem::styled(
                format!(
                    "Tokens: {} (P: {}, C: {})",
                    usage.total_tokens, usage.prompt_tokens, usage.completion_tokens
                ),
                Style::default().fg(Color::Cyan),
            ),
        );
    }
    if !state.pending_images.is_empty() {
        right.insert(
            0,
            StatusItem::new(format!("Imgs: {}", state.pending_images.len())),
        );
    }

    ViewNode::StatusLine(StatusLineNode {
        left,
        center,
        right,
        base_style: Style::default().bg(Color::DarkGray).fg(Color::White),
        separator: " │ ".to_string(),
    })
}

fn role_style(role: &ChatRole) -> (Style, String) {
    match role {
        ChatRole::User => (
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
            role.label(),
        ),
        ChatRole::Assistant => (
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            role.label(),
        ),
        ChatRole::System => (
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            role.label(),
        ),
        ChatRole::Agent(_) => (
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
            role.label(),
        ),
    }
}

fn to_ratatui_span(span: &LegacySpan) -> Span<'static> {
    Span::styled(span.content.clone(), to_ratatui_style(span.style))
}

#[allow(dead_code)]
fn to_ratatui_line(line: &LegacyLine) -> Line<'static> {
    Line::from(
        line.spans
            .iter()
            .map(to_ratatui_span)
            .collect::<Vec<Span<'static>>>(),
    )
}

fn to_ratatui_style(style: LegacyStyle) -> Style {
    let mut out = Style::default();
    if style.fg != LegacyColor::Reset {
        out = out.fg(to_ratatui_color(style.fg));
    }
    if style.bg != LegacyColor::Reset {
        out = out.bg(to_ratatui_color(style.bg));
    }
    let m = style.modifier;
    let mut mods = Modifier::empty();
    if m.contains(LegacyModifier::BOLD) {
        mods |= Modifier::BOLD;
    }
    if m.contains(LegacyModifier::DIM) {
        mods |= Modifier::DIM;
    }
    if m.contains(LegacyModifier::ITALIC) {
        mods |= Modifier::ITALIC;
    }
    if m.contains(LegacyModifier::UNDERLINED) {
        mods |= Modifier::UNDERLINED;
    }
    if m.contains(LegacyModifier::SLOW_BLINK) {
        mods |= Modifier::SLOW_BLINK;
    }
    if m.contains(LegacyModifier::RAPID_BLINK) {
        mods |= Modifier::RAPID_BLINK;
    }
    if m.contains(LegacyModifier::REVERSED) {
        mods |= Modifier::REVERSED;
    }
    if m.contains(LegacyModifier::HIDDEN) {
        mods |= Modifier::HIDDEN;
    }
    if m.contains(LegacyModifier::CROSSED_OUT) {
        mods |= Modifier::CROSSED_OUT;
    }
    if !mods.is_empty() {
        out = out.add_modifier(mods);
    }
    out
}

fn to_ratatui_color(color: LegacyColor) -> Color {
    match color {
        LegacyColor::Reset => Color::Reset,
        LegacyColor::Black => Color::Black,
        LegacyColor::DarkGrey => Color::DarkGray,
        LegacyColor::Red | LegacyColor::DarkRed => Color::Red,
        LegacyColor::Green | LegacyColor::DarkGreen => Color::Green,
        LegacyColor::Yellow | LegacyColor::DarkYellow => Color::Yellow,
        LegacyColor::Blue | LegacyColor::DarkBlue => Color::Blue,
        LegacyColor::Magenta | LegacyColor::DarkMagenta => Color::Magenta,
        LegacyColor::Cyan | LegacyColor::DarkCyan => Color::Cyan,
        LegacyColor::White => Color::White,
        LegacyColor::Grey => Color::Gray,
        LegacyColor::LightRed => Color::LightRed,
        LegacyColor::LightGreen => Color::LightGreen,
        LegacyColor::LightYellow => Color::LightYellow,
        LegacyColor::LightBlue => Color::LightBlue,
        LegacyColor::LightMagenta => Color::LightMagenta,
        LegacyColor::LightCyan => Color::LightCyan,
        LegacyColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
        LegacyColor::Indexed(i) => Color::Indexed(i),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ChatMessage;
    use crate::state::AppState;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use spec_ai_tui_bridge::{DioxusTuiBridge, render_view};

    fn render_via_dioxus(state: AppState, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut bridge = DioxusTuiBridge::new(state, tui_root);
        bridge.draw(&mut terminal).unwrap();
        terminal.backend().buffer().clone()
    }

    fn buffer_to_string(buf: &ratatui::buffer::Buffer) -> String {
        let area = buf.area;
        let mut out = String::new();
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn activity_text(activity: &ToolActivity, expanded: bool) -> String {
        activity_lines(activity, "09:47:12", expanded, 120)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn shell_activity_shows_running_tail_then_final_status_and_expansion() {
        let mut activity = ToolActivity::new(
            "shell",
            serde_json::json!({"command":"npm install","working_dir":"/workspace/food-truck","timeout_ms":60000}),
        );
        for i in 0..5 {
            activity.push_output(
                spec_ai_core::tools::ToolOutputStream::Stdout,
                &format!("output{i}"),
            );
        }
        let collapsed = activity_text(&activity, false);
        assert!(collapsed.contains("$ npm install"));
        assert!(collapsed.contains("/workspace/food-truck"));
        assert!(collapsed.contains("running"));
        assert!(!collapsed.contains("output1"));
        assert!(collapsed.contains("output2"));
        assert!(activity_text(&activity, true).contains("output0"));
        activity.finish(
            true,
            Some(r#"{"exit_code":0,"duration_ms":42100}"#.into()),
            None,
        );
        let collapsed = activity_text(&activity, false);
        assert!(collapsed.contains("✓ exit 0 · 42.1s"));
        assert!(!collapsed.contains("output4"));
        activity.finish(
            false,
            None,
            Some(r#"{"exit_code":1,"duration_ms":3200,"stderr":"failure"}"#.into()),
        );
        assert!(activity_text(&activity, false).contains("✗ exit 1 · 3.2s · failure"));
    }

    #[test]
    fn file_write_hides_contents_until_expanded_and_caps_them() {
        let content = (0..25)
            .map(|i| format!("secret{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let activity = ToolActivity::new(
            "file_write",
            serde_json::json!({"path":"/tmp/file","content":content}),
        );
        let collapsed = activity_text(&activity, false);
        assert!(collapsed.contains("/tmp/file"));
        assert!(collapsed.contains("bytes"));
        assert!(!collapsed.contains("secret"));
        let expanded = activity_text(&activity, true);
        assert!(expanded.contains("secret19"));
        assert!(!expanded.contains("secret20"));
    }

    #[test]
    fn role_style_user_returns_green() {
        let (style, label) = role_style(&ChatRole::User);
        assert_eq!(style.fg, Some(Color::Green));
        assert_eq!(label, "User");
    }

    #[test]
    fn role_style_assistant_returns_cyan() {
        let (style, label) = role_style(&ChatRole::Assistant);
        assert_eq!(style.fg, Some(Color::Cyan));
        assert_eq!(label, "Assistant");
    }

    #[test]
    fn role_style_system_returns_yellow() {
        let (style, label) = role_style(&ChatRole::System);
        assert_eq!(style.fg, Some(Color::Yellow));
        assert_eq!(label, "System");
    }

    #[test]
    fn role_style_agent_returns_magenta() {
        let (style, label) = role_style(&ChatRole::Agent("test".to_string()));
        assert_eq!(style.fg, Some(Color::Magenta));
        assert_eq!(label, "Agent test");
    }

    #[test]
    fn role_style_all_are_bold() {
        let roles = [
            ChatRole::User,
            ChatRole::Assistant,
            ChatRole::System,
            ChatRole::Agent("x".to_string()),
        ];
        for role in &roles {
            let (style, _) = role_style(role);
            assert!(
                style.add_modifier.contains(Modifier::BOLD),
                "Style for {:?} should be bold",
                role
            );
        }
    }

    #[test]
    fn render_includes_active_model_label() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = AppState::new(rx);
        state.active_agent = Some("default".to_string());
        state.active_model = Some("openai/gpt-5".to_string());
        state.busy = false;
        state.status = "Status: awaiting input".to_string();

        let buf = render_via_dioxus(state, 100, 20);
        let rendered = buffer_to_string(&buf);
        assert!(rendered.contains("Model: openai/gpt-5"), "{rendered}");
    }

    #[test]
    fn render_indicates_yolo_mode() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = AppState::new(rx);
        state.yolo_mode_active = true;

        let buf = render_via_dioxus(state, 100, 20);
        let area = buf.area;
        let status_line: String = (area.x..area.right())
            .map(|x| buf[(x, area.bottom() - 1)].symbol())
            .collect();
        assert!(status_line.contains("YOLO MODE ACTIVE"), "{status_line}");
    }

    #[test]
    fn render_chat_applies_markdown_styles_to_assistant_messages() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = AppState::new(rx);
        state
            .messages
            .push(ChatMessage::assistant("A **bold** answer"));

        let chat_node = build_chat_node(&state, 80);
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|f| render_view(f, f.area(), &chat_node))
            .unwrap();
        let buf = terminal.backend().buffer();

        let mut rendered = String::new();
        let mut bold_cells = 0;
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let cell = &buf[(x, y)];
                rendered.push_str(cell.symbol());
                if cell.modifier.contains(Modifier::BOLD) && "bold".contains(cell.symbol()) {
                    bold_cells += 1;
                }
            }
        }

        assert!(rendered.contains("A bold answer"), "{rendered}");
        assert!(!rendered.contains("**bold**"), "{rendered}");
        assert_eq!(bold_cells, 4);
    }

    #[test]
    fn render_chat_styles_inline_and_display_math_without_delimiters() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = AppState::new(rx);
        state.messages.push(ChatMessage::assistant(
            "Euler: $e^{i\\pi}+1=0$\n$$\\int_0^1 x^2\\,dx = \\frac{1}{3}$$",
        ));

        let chat_node = build_chat_node(&state, 100);
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal
            .draw(|f| render_view(f, f.area(), &chat_node))
            .unwrap();
        let buf = terminal.backend().buffer();

        let rendered: String = buf.content.iter().map(|cell| cell.symbol()).collect();
        assert!(rendered.contains("e^(iπ)+1=0"), "{rendered}");
        assert!(rendered.contains("∫₀¹ x² dx = 1/3"), "{rendered}");
        assert!(!rendered.contains('$'), "{rendered}");
        assert!(
            buf.content
                .iter()
                .any(|cell| cell.fg == Color::Magenta && "π".contains(cell.symbol()))
        );
    }

    #[test]
    fn dioxus_view_tree_dynamically_includes_goal_and_jobs_panels() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let state = AppState::new(rx);
        let mut bridge = DioxusTuiBridge::new(state, tui_root);

        // Baseline: 4 panels (Chat, Input, Reasoning, StatusLine)
        match bridge.rebuild_view(100, 24) {
            ViewNode::Column(col) => assert_eq!(col.children.len(), 4),
            other => panic!("expected Column root, got {other:?}"),
        }

        // Add standing goal + job notice -> 6 panels
        {
            let mut st = bridge.state_mut();
            st.goal_panel = Some(vec!["Goal: ship Dioxus/Ratatui bridge".into()]);
            st.jobs.push(spec_ai_supervisor::JobNotice {
                session_id: "sess-1".into(),
                job_id: spec_ai_supervisor::JobId::new("job-1"),
                kind: spec_ai_supervisor::JobKind::Process,
                label: Some("cargo test".into()),
                state: spec_ai_supervisor::JobState::Running,
                reason: spec_ai_supervisor::ReasonCode::Started,
            });
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
        bridge.draw(&mut terminal).unwrap();
        let rendered = buffer_to_string(terminal.backend().buffer());
        assert!(rendered.contains("Standing goal"), "{rendered}");
        assert!(
            rendered.contains("Goal: ship Dioxus/Ratatui bridge"),
            "{rendered}"
        );
        assert!(rendered.contains("Jobs · 1 live"), "{rendered}");
        assert!(rendered.contains("cargo test"), "{rendered}");
    }

    #[test]
    fn ansi_styled_activity_result_wraps_to_available_width() {
        let mut activity = ToolActivity::new("search", serde_json::json!({"q": "test"}));
        let long_ansi = format!("\x1b[32m{}\x1b[0m", "A".repeat(45));
        activity.finish(true, Some(long_ansi), None);

        let lines = activity_lines(&activity, "09:47:12", true, 24);
        // Each wrapped row has "  │ " (4 chars) + up to 20 content chars -> 3 rows for 45 A's.
        let green_rows: Vec<String> = lines
            .iter()
            .filter(|line| {
                line.spans
                    .iter()
                    .any(|s| s.style.fg == Some(Color::Green) && s.content.contains('A'))
            })
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert_eq!(
            green_rows.len(),
            3,
            "expected 3 wrapped ANSI rows: {green_rows:?}"
        );
        assert!(green_rows.iter().all(|row| row.starts_with("  │ ")));
        let total_as: usize = green_rows
            .iter()
            .map(|row| row.chars().filter(|&c| c == 'A').count())
            .sum();
        assert_eq!(total_as, 45);
    }

    #[test]
    fn build_view_clamped_caps_scroll_offset_at_top_of_conversation() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = AppState::new(rx);
        for i in 0..15 {
            state
                .messages
                .push(crate::models::ChatMessage::user(format!("message {i}")));
        }
        state.scroll_offset = 999;

        let view = build_view_clamped(&mut state, 80, 24);
        let ViewNode::Column(col) = view else {
            panic!("expected column view");
        };
        let Some(ViewNode::RichPanel(panel)) = col.children.first() else {
            panic!("expected chat rich panel");
        };
        // Viewport height 24 minus input(6) + reasoning(3) + status(1) + borders(2) = 12 inner rows.
        let expected_max = panel.lines.len().saturating_sub(12) as u16;
        assert_eq!(state.scroll_offset, expected_max);
        assert_eq!(panel.scroll_from_bottom, Some(expected_max));
    }
}
