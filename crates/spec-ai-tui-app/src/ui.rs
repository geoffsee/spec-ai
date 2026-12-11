use crate::handlers;
use crate::models::{ActivityState, ChatRole, ToolActivity, format_duration, format_elapsed};
use crate::state::{AppState, PanelFocus};
use spec_ai_tui::{
    buffer::Buffer,
    geometry::Rect,
    layout::{Constraint, Layout},
    style::{Color, Line, MarkdownConfig, Span, Style, parse_markdown},
    widget::{
        StatefulWidget, Widget,
        builtin::{Block, Editor, SlashCommand, SlashMenu, StatusBar, StatusSection},
    },
};

pub fn render(state: &AppState, area: Rect, buf: &mut Buffer) {
    let goal_height = state
        .goal_panel
        .as_ref()
        .map_or(0, |lines| lines.len().min(8) as u16 + 2);
    let jobs_height = if state.jobs.is_empty() {
        0
    } else {
        state.jobs.len().min(JOBS_SHOWN) as u16 + 2
    };
    let layout = Layout::vertical()
        .constraints([
            Constraint::Fill(1),
            Constraint::Fixed(goal_height),
            Constraint::Fixed(jobs_height),
            Constraint::Fixed(6),
            Constraint::Fixed(3),
            Constraint::Fixed(1),
        ])
        .split(area);

    render_chat(state, layout[0], buf);
    if goal_height > 0 {
        render_goal(state, layout[1], buf);
    }
    if jobs_height > 0 {
        render_jobs(state, layout[2], buf);
    }
    render_input(state, layout[3], buf);
    render_reasoning(state, layout[4], buf);
    render_status(state, layout[5], buf);
}

fn render_goal(state: &AppState, area: Rect, buf: &mut Buffer) {
    let block = Block::bordered()
        .title("Standing goal · /goal status · /goal pause · /goal resume")
        .border_style(Style::new().fg(Color::Cyan));
    Widget::render(&block, area, buf);
    let inner = block.inner(area);
    if let Some(lines) = &state.goal_panel {
        for (row, line) in lines.iter().take(inner.height as usize).enumerate() {
            let text: String = line.chars().take(inner.width as usize).collect();
            buf.set_string(
                inner.x,
                inner.y + row as u16,
                &text,
                Style::new().fg(Color::White),
            );
        }
    }
}

const JOBS_SHOWN: usize = 4;

fn render_jobs(state: &AppState, area: Rect, buf: &mut Buffer) {
    let live = state.jobs.iter().filter(|j| !j.state.is_terminal()).count();
    let block = Block::bordered()
        .title(format!(
            "Jobs · {live} live · /job <id> · /job-output <id> · /cancel-job <id>"
        ))
        .border_style(Style::new().fg(Color::DarkGrey));
    Widget::render(&block, area, buf);
    let inner = block.inner(area);
    let start = state.jobs.len().saturating_sub(JOBS_SHOWN);
    for (row, job) in state.jobs[start..].iter().enumerate() {
        if row as u16 >= inner.height {
            break;
        }
        let color = match job.state {
            spec_ai_supervisor::JobState::Succeeded => Color::Green,
            spec_ai_supervisor::JobState::Running | spec_ai_supervisor::JobState::Starting => {
                Color::Yellow
            },
            s if s.is_terminal() => Color::Red,
            _ => Color::White,
        };
        let line = format!(
            "{}  {:<7} {:<11} {:<24} {}",
            job.job_id,
            job.kind.as_str(),
            format!("{:?}", job.state),
            format!("{:?}", job.reason),
            job.label.as_deref().unwrap_or("")
        );
        buf.set_string(inner.x, inner.y + row as u16, &line, Style::new().fg(color));
    }
}

fn render_chat(state: &AppState, area: Rect, buf: &mut Buffer) {
    let border_style = if state.focus == PanelFocus::Chat {
        Style::new().fg(Color::Cyan)
    } else {
        Style::new().fg(Color::DarkGrey)
    };

    let title = match (&state.active_agent, &state.active_model) {
        (Some(agent), Some(model)) => format!("Conversation · Agent: {} · Model: {}", agent, model),
        (Some(agent), None) => format!("Conversation · Agent: {}", agent),
        (None, Some(model)) => format!("Conversation · Model: {}", model),
        (None, None) => "Conversation".to_string(),
    };

    let block = Block::bordered().title(title).border_style(border_style);
    Widget::render(&block, area, buf);

    let inner = block.inner(area);
    if inner.is_empty() {
        return;
    }

    let content_width = inner.width.saturating_sub(1) as usize;
    let mut lines: Vec<Line> = Vec::new();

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
            lines.push(Line::empty());
            continue;
        }
        // Check if this is a streaming message that hasn't received content yet
        let is_waiting = state.is_streaming_message(idx) && message.content.is_empty();

        let (style, label) = if is_waiting {
            (Style::new().fg(Color::Yellow).bold(), "Working".to_string())
        } else {
            role_style(&message.role)
        };

        lines.push(Line::from_spans([
            Span::styled(
                format!("[{}] ", message.timestamp),
                Style::new().fg(Color::DarkGrey),
            ),
            Span::styled(label.to_string(), style),
        ]));

        // Parse markdown and add prefix to each line
        let parsed = parse_markdown(&message.content, &md_config);
        for md_line in parsed.lines {
            // Add indent prefix
            let mut prefixed_spans = vec![Span::raw("  ".to_string())];
            prefixed_spans.extend(md_line.spans);
            lines.push(Line::from_spans(prefixed_spans));
        }

        lines.push(Line::empty());
    }

    let visible_height = inner.height as usize;
    let total_lines = lines.len();
    let scroll = state.scroll_offset as usize;
    let start = if total_lines > visible_height + scroll {
        total_lines - visible_height - scroll
    } else {
        0
    };
    let end = (start + visible_height).min(total_lines);

    for (i, line) in lines[start..end].iter().enumerate() {
        let y = inner.y + i as u16;
        if y >= inner.bottom() {
            break;
        }
        buf.set_line(inner.x, y, line);
    }

    if total_lines > visible_height {
        let scrollbar_height = inner.height.saturating_sub(1);
        let thumb_pos = if total_lines > 0 {
            ((start as u32 * scrollbar_height as u32) / total_lines as u32) as u16
        } else {
            0
        };

        for y in 0..scrollbar_height {
            let char = if y == thumb_pos { "█" } else { "░" };
            buf.set_string(
                inner.right().saturating_sub(1),
                inner.y + y,
                char,
                Style::new().fg(Color::DarkGrey),
            );
        }
    }
}

fn activity_lines(
    activity: &ToolActivity,
    timestamp: &str,
    expanded: bool,
    width: usize,
) -> Vec<Line> {
    let (symbol, label, color) = match activity.state {
        ActivityState::Running => ("▶", "running", Color::White),
        ActivityState::AwaitingApproval => ("▶", "awaiting approval", Color::Yellow),
        ActivityState::Denied => ("✗", "denied", Color::Red),
        ActivityState::Succeeded => ("✓", "succeeded", Color::Green),
        ActivityState::Failed => ("✗", "failed", Color::Red),
    };
    let mut lines = vec![Line::from_spans([
        Span::styled(format!("[{timestamp}] "), Style::new().fg(Color::DarkGrey)),
        Span::styled(
            format!(
                "{symbol} {} · {label} {}",
                activity.tool_name,
                format_elapsed(activity.elapsed())
            ),
            Style::new().fg(color),
        ),
    ])];
    let mut append = |text: &str, color: Color| {
        // Literal tool data must not be interpreted as markdown.
        let chars: Vec<char> = text.chars().collect();
        for chunk in chars.chunks(width.saturating_sub(4).max(1)) {
            lines.push(Line::from_spans([Span::styled(
                format!("  │ {}", chunk.iter().collect::<String>()),
                Style::new().fg(color),
            )]));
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
            append(line, Color::DarkGrey);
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
            Color::DarkGrey
        };
        append(&line.text, color);
    }
    if expanded && activity.output.is_empty() {
        if let Some(result) = activity.result.as_deref().or(activity.error.as_deref()) {
            let output: Vec<_> = result.lines().collect();
            for line in output.iter().skip(output.len().saturating_sub(40)) {
                append(line, Color::DarkGrey);
            }
        }
    }
    lines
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

fn render_input(state: &AppState, area: Rect, buf: &mut Buffer) {
    let border_style = if state.focus == PanelFocus::Input {
        Style::new().fg(Color::Cyan)
    } else {
        Style::new().fg(Color::DarkGrey)
    };

    let block = Block::bordered().title("Input").border_style(border_style);
    Widget::render(&block, area, buf);

    let inner = block.inner(area);
    if inner.is_empty() {
        return;
    }

    let help_text = if state.editor.show_slash_menu {
        "↑/↓: select | Enter: run"
    } else {
        "Ctrl+C: quit | Ctrl+L: clear | / commands | Alt+b/f: word nav"
    };
    buf.set_string(
        inner.x,
        inner.y,
        help_text,
        Style::new().fg(Color::DarkGrey),
    );

    buf.set_string(inner.x, inner.y + 1, "▸ ", Style::new().fg(Color::Green));

    let editor_height = inner.height.saturating_sub(1);
    let editor_area = Rect::new(
        inner.x + 2,
        inner.y + 1,
        inner.width.saturating_sub(2),
        editor_height,
    );
    let editor = Editor::new()
        .placeholder("Ask spec-ai or run /commands...")
        .style(Style::new().fg(Color::White));

    let mut editor_state = state.editor.clone();
    editor.render(editor_area, buf, &mut editor_state);

    if state.editor.show_slash_menu {
        let filtered_commands = handlers::slash_menu_commands(state);

        if !filtered_commands.is_empty() {
            let menu = SlashMenu::new()
                .commands(filtered_commands)
                .query(&state.editor.slash_query);

            let menu_area = Rect::new(
                inner.x + 2,
                area.y,
                inner.width.saturating_sub(2).min(50),
                area.height,
            );

            let mut menu_state = state.slash_menu.clone();
            menu.render(menu_area, buf, &mut menu_state);
        }
    }
}

fn render_reasoning(state: &AppState, area: Rect, buf: &mut Buffer) {
    let block = Block::bordered().title("Reasoning");
    Widget::render(&block, area, buf);

    let inner = block.inner(area);
    if inner.is_empty() {
        return;
    }

    let spinner_frames = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    let spinner = if state.busy {
        spinner_frames[(state.tick / 2) as usize % spinner_frames.len()]
    } else {
        '◇'
    };

    let entries = if state.reasoning.is_empty() {
        vec!["Waiting for backend...".to_string()]
    } else {
        state.reasoning.clone()
    };

    for (idx, line) in entries.iter().take(inner.height as usize).enumerate() {
        let prefix = if idx == 0 {
            format!("{spinner} ")
        } else {
            "  ".to_string()
        };
        let rendered = format!("{prefix}{line}");
        buf.set_string(
            inner.x,
            inner.y + idx as u16,
            &rendered,
            Style::new().fg(Color::White),
        );
    }
}

fn render_status(state: &AppState, area: Rect, buf: &mut Buffer) {
    let mut left_sections = vec![StatusSection::new(format!(
        "Effort: {}",
        state
            .effort
            .map(|e| e.to_string())
            .unwrap_or_else(|| "default".into())
    ))];
    if state.plan_mode_active {
        left_sections.push(
            StatusSection::new("PLAN MODE ACTIVE").style(Style::new().fg(Color::Yellow).bold()),
        );
    }
    if state.yolo_mode_active {
        left_sections
            .push(StatusSection::new("YOLO MODE ACTIVE").style(Style::new().fg(Color::Red).bold()));
    }
    left_sections.push(StatusSection::new(state.status_text()));
    if let Some(err) = &state.error {
        left_sections
            .push(StatusSection::new(format!("Error: {}", err)).style(Style::new().fg(Color::Red)));
    }

    let center_sections = if state.busy {
        vec![StatusSection::new("Working").style(Style::new().fg(Color::Yellow))]
    } else {
        vec![StatusSection::new("Idle").style(Style::new().fg(Color::Green))]
    };

    let mut right_sections = vec![
        StatusSection::new("Tab: scroll/chat"),
        StatusSection::new("Ctrl+O: details"),
        StatusSection::new("Ctrl+C: quit"),
    ];
    if let Some(model) = &state.active_model {
        right_sections.insert(0, StatusSection::new(format!("Model: {}", model)));
    }
    if let Some(usage) = &state.token_usage {
        right_sections.insert(
            0,
            StatusSection::new(format!(
                "Tokens: {} (P: {}, C: {})",
                usage.total_tokens, usage.prompt_tokens, usage.completion_tokens
            ))
            .style(Style::new().fg(Color::Cyan)),
        );
    }
    if !state.pending_images.is_empty() {
        right_sections.insert(
            0,
            StatusSection::new(format!("Imgs: {}", state.pending_images.len())),
        );
    }

    let bar = StatusBar::new()
        .left(left_sections)
        .center(center_sections)
        .right(right_sections)
        .style(Style::new().bg(Color::DarkGrey).fg(Color::White));

    Widget::render(&bar, area, buf);
}

fn role_style(role: &ChatRole) -> (Style, String) {
    match role {
        ChatRole::User => (Style::new().fg(Color::Green).bold(), role.label()),
        ChatRole::Assistant => (Style::new().fg(Color::Cyan).bold(), role.label()),
        ChatRole::System => (Style::new().fg(Color::Yellow).bold(), role.label()),
        ChatRole::Agent(_) => (Style::new().fg(Color::Magenta).bold(), role.label()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ChatMessage;
    use crate::state::AppState;
    use spec_ai_tui::buffer::Buffer;
    use spec_ai_tui::style::Modifier;

    fn activity_text(activity: &ToolActivity, expanded: bool) -> String {
        activity_lines(activity, "09:47:12", expanded, 120)
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.as_str()))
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
        assert_eq!(style.fg, Color::Green);
        assert_eq!(label, "User");
    }

    #[test]
    fn role_style_assistant_returns_cyan() {
        let (style, label) = role_style(&ChatRole::Assistant);
        assert_eq!(style.fg, Color::Cyan);
        assert_eq!(label, "Assistant");
    }

    #[test]
    fn role_style_system_returns_yellow() {
        let (style, label) = role_style(&ChatRole::System);
        assert_eq!(style.fg, Color::Yellow);
        assert_eq!(label, "System");
    }

    #[test]
    fn role_style_agent_returns_magenta() {
        let (style, label) = role_style(&ChatRole::Agent("test".to_string()));
        assert_eq!(style.fg, Color::Magenta);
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
                style.modifier.contains(Modifier::BOLD),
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

        let area = Rect::new(0, 0, 100, 20);
        let mut buf = Buffer::new(area);
        render(&state, area, &mut buf);

        let mut rendered = String::new();
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                if let Some(cell) = buf.get(x, y) {
                    rendered.push_str(&cell.symbol);
                }
            }
            rendered.push('\n');
        }

        assert!(rendered.contains("Model: openai/gpt-5"));
    }

    #[test]
    fn render_indicates_yolo_mode() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = AppState::new(rx);
        state.yolo_mode_active = true;

        let area = Rect::new(0, 0, 100, 20);
        let mut buf = Buffer::new(area);
        render(&state, area, &mut buf);

        let status_line: String = (area.x..area.right())
            .filter_map(|x| buf.get(x, area.bottom() - 1))
            .map(|cell| cell.symbol.as_str())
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

        let area = Rect::new(0, 0, 80, 20);
        let mut buf = Buffer::new(area);
        render_chat(&state, area, &mut buf);

        let mut rendered = String::new();
        let mut bold_cells = 0;
        for y in 0..area.height {
            for x in 0..area.width {
                let Some(cell) = buf.get(x, y) else {
                    continue;
                };
                rendered.push_str(&cell.symbol);
                if cell.modifier.contains(Modifier::BOLD) && "bold".contains(cell.symbol.as_str()) {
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

        let area = Rect::new(0, 0, 100, 20);
        let mut buf = Buffer::new(area);
        render_chat(&state, area, &mut buf);

        let rendered: String = buf
            .iter()
            .map(|(_, _, cell)| cell.symbol.as_str())
            .collect();
        assert!(rendered.contains("e^(iπ)+1=0"), "{rendered}");
        assert!(rendered.contains("∫₀¹ x² dx = 1/3"), "{rendered}");
        assert!(!rendered.contains('$'), "{rendered}");
        assert!(buf.iter().any(|(_, _, cell)| {
            cell.fg == Color::Magenta && "π".contains(cell.symbol.as_str())
        }));
    }
}
