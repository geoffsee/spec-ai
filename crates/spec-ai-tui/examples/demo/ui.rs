#![allow(clippy::all)]
//! Rendering routines for the demo application.

use crate::models::ProcessStatus;
use crate::state::{DemoState, OnboardingStep, Panel};
use spec_ai_tui::{
    buffer::Buffer,
    geometry::Rect,
    layout::{Constraint, Layout},
    style::{Color, Line, Span, Style, truncate, wrap_text},
    widget::{
        StatefulWidget, Widget,
        builtin::{Block, Editor, Overlay, SlashCommand, SlashMenu, StatusBar, StatusSection},
    },
};

pub fn render(state: &DemoState, area: Rect, buf: &mut Buffer) {
    // Main layout: content + status
    let main_chunks = Layout::vertical()
        .constraints([
            Constraint::Fill(1),  // Main content
            Constraint::Fixed(3), // Reasoning panel
            Constraint::Fixed(1), // Status bar
        ])
        .split(area);

    // Content layout: chat + input
    let content_chunks = Layout::vertical()
        .constraints([
            Constraint::Fill(1),  // Chat
            Constraint::Fixed(8), // Input area (taller for wrapped text)
        ])
        .split(main_chunks[0]);

    render_chat(state, content_chunks[0], buf);
    render_input(state, content_chunks[1], buf);
    render_reasoning(state, main_chunks[1], buf);
    render_status(state, main_chunks[2], buf);
    render_listen_overlay(state, content_chunks[0], buf);

    if state.onboarding.active {
        render_onboarding(state, area, buf);
        if state.onboarding.show_policy_modal {
            render_policy_modal(state, area, buf);
        }
        return;
    }

    if state.show_process_panel {
        render_process_overlay(state, area, buf);
    }
    if state.show_history {
        render_history_overlay(state, area, buf);
    }
    if state.viewing_logs.is_some() {
        render_log_overlay(state, area, buf);
    }
}

fn render_chat(state: &DemoState, area: Rect, buf: &mut Buffer) {
    // Draw border
    let border_style = if state.focus == Panel::Agent {
        Style::new().fg(Color::Cyan)
    } else {
        Style::new().fg(Color::DarkGrey)
    };

    let block = Block::bordered().title("Agent").border_style(border_style);
    Widget::render(&block, area, buf);

    let inner = block.inner(area);
    if inner.is_empty() {
        return;
    }

    // Reserve 1 char for scrollbar
    let content_width = inner.width.saturating_sub(1) as usize;

    // Build chat content with word wrapping
    let mut lines: Vec<Line> = Vec::new();

    for msg in &state.messages {
        // Role header
        let (role_style, role_display) = match msg.role.as_str() {
            "user" => (Style::new().fg(Color::Green).bold(), "User".to_string()),
            "assistant" => (Style::new().fg(Color::Cyan).bold(), "Assistant".to_string()),
            "system" => (Style::new().fg(Color::Yellow).bold(), "System".to_string()),
            "tool" => {
                let name = msg.tool_name.as_deref().unwrap_or("tool");
                (
                    Style::new().fg(Color::Magenta).bold(),
                    format!("⚙ {}", name),
                )
            },
            _ => (Style::new().fg(Color::White), msg.role.clone()),
        };

        // Add prompt indicator if this is a prompt message
        if msg.is_prompt {
            lines.push(Line::from_spans([
                Span::styled(
                    format!("[{}] ", msg.timestamp),
                    Style::new().fg(Color::DarkGrey),
                ),
                Span::styled(format!("{}:", role_display), role_style),
                Span::styled(
                    " (waiting for input)",
                    Style::new().fg(Color::Yellow).italic(),
                ),
            ]));
        } else {
            lines.push(Line::from_spans([
                Span::styled(
                    format!("[{}] ", msg.timestamp),
                    Style::new().fg(Color::DarkGrey),
                ),
                Span::styled(format!("{}:", role_display), role_style),
            ]));
        }

        // Content lines with word wrapping
        // Tool messages get a special background indicator
        let is_tool = msg.role == "tool";
        let content_style = if is_tool {
            Style::new().fg(Color::DarkGrey)
        } else {
            Style::new()
        };
        let prefix = if is_tool { "  │ " } else { "  " };

        let content_to_render = if is_tool {
            condensed_tool_summary(&msg.content, content_width)
        } else {
            msg.content.clone()
        };

        for content_line in content_to_render.lines() {
            let prefixed = format!("{}{}", prefix, content_line);
            let wrapped = wrap_text(&prefixed, content_width, prefix);
            for wrapped_line in wrapped {
                if is_tool {
                    lines.push(Line::styled(wrapped_line, content_style));
                } else {
                    lines.push(Line::raw(wrapped_line));
                }
            }
        }

        lines.push(Line::empty());
    }

    // Add streaming content
    if let Some(ref streaming) = state.streaming {
        lines.push(Line::from_spans([
            Span::styled("[--:--] ", Style::new().fg(Color::DarkGrey)),
            Span::styled("Assistant:", Style::new().fg(Color::Cyan).bold()),
            Span::styled(" (streaming...)", Style::new().fg(Color::DarkGrey).italic()),
        ]));

        for content_line in streaming.lines() {
            let prefixed = format!("  {}", content_line);
            let wrapped = wrap_text(&prefixed, content_width, "  ");
            for wrapped_line in wrapped {
                lines.push(Line::raw(wrapped_line));
            }
        }

        // Blinking cursor - always include line to prevent bobbing
        let cursor_char = if state.tick % 10 < 5 { "█" } else { " " };
        lines.push(Line::styled(
            format!("  {}", cursor_char),
            Style::new().fg(Color::Cyan),
        ));
    }

    // Calculate visible lines
    let visible_height = inner.height as usize;
    let total_lines = lines.len();
    let scroll = state.scroll_offset as usize;

    // Scroll from bottom
    let start = if total_lines > visible_height + scroll {
        total_lines - visible_height - scroll
    } else {
        0
    };
    let end = (start + visible_height).min(total_lines);

    // Render visible lines
    for (i, line) in lines[start..end].iter().enumerate() {
        let y = inner.y + i as u16;
        if y >= inner.bottom() {
            break;
        }
        buf.set_line(inner.x, y, line);
    }

    // Scroll indicator
    if total_lines > visible_height {
        let scrollbar_height = inner.height.saturating_sub(2);
        let thumb_pos = if total_lines > 0 {
            ((start as u32 * scrollbar_height as u32) / total_lines as u32) as u16
        } else {
            0
        };

        for y in 0..scrollbar_height {
            let char = if y == thumb_pos { "█" } else { "░" };
            buf.set_string(
                inner.right().saturating_sub(1),
                inner.y + 1 + y,
                char,
                Style::new().fg(Color::DarkGrey),
            );
        }
    }
}

fn render_input(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let border_style = if state.focus == Panel::Input {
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

    // Help text at top
    let help_text = if state.editor.show_slash_menu {
        "↑/↓: select | Tab: autocomplete | Enter: execute | Esc: cancel"
    } else {
        "Ctrl+C: quit | Ctrl+L: clear | / commands | Ctrl+Z: undo | Alt+b/f: word nav"
    };
    buf.set_string(
        inner.x,
        inner.y,
        help_text,
        Style::new().fg(Color::DarkGrey),
    );

    // Prompt on second line
    buf.set_string(inner.x, inner.y + 1, "▸ ", Style::new().fg(Color::Green));

    // Editor field - uses remaining height
    let editor_height = inner.height.saturating_sub(1); // Leave 1 line for help
    let editor_area = Rect::new(
        inner.x + 2,
        inner.y + 1,
        inner.width.saturating_sub(2),
        editor_height,
    );
    let editor = Editor::new()
        .placeholder("Type a message... (/ for commands)")
        .style(Style::new().fg(Color::White));

    let mut editor_state = state.editor.clone();
    editor.render(editor_area, buf, &mut editor_state);

    // Render slash menu if active
    if state.editor.show_slash_menu {
        // Create the menu widget
        let filtered_commands: Vec<SlashCommand> = state
            .slash_commands
            .iter()
            .filter(|cmd| cmd.matches(&state.editor.slash_query))
            .cloned()
            .collect();

        if !filtered_commands.is_empty() {
            let menu = SlashMenu::new()
                .commands(filtered_commands)
                .query(&state.editor.slash_query);

            // Position the menu relative to the input area
            // Menu will render above the input
            let menu_area = Rect::new(
                inner.x + 2,
                area.y, // Use the full input area for positioning
                inner.width.saturating_sub(2).min(50),
                area.height,
            );

            let mut menu_state = state.slash_menu.clone();
            menu_state.visible = true;
            menu.render(menu_area, buf, &mut menu_state);
        }
    }
}

fn condensed_tool_summary(content: &str, content_width: usize) -> String {
    let summary_width = content_width.max(40).min(200);
    let mut lines: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();

    if lines.is_empty() {
        return truncate(content, summary_width);
    }

    let extra_lines = lines.len().saturating_sub(3);
    lines.truncate(3);

    let mut summary = lines.join(" • ");
    if extra_lines > 0 {
        summary.push_str(&format!(" ... (+{} more)", extra_lines));
    }

    let condensed = truncate(&summary, summary_width);
    if condensed != summary {
        truncate(&format!("{} (condensed)", condensed), summary_width)
    } else {
        condensed
    }
}

fn render_reasoning(state: &DemoState, area: Rect, buf: &mut Buffer) {
    // Background
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if let Some(cell) = buf.get_mut(x, y) {
                cell.bg = Color::Rgb(25, 25, 35);
            }
        }
    }

    // Left border accent
    for y in area.y..area.bottom() {
        if let Some(cell) = buf.get_mut(area.x, y) {
            cell.symbol = "│".to_string();
            cell.fg = Color::Rgb(60, 60, 80);
        }
    }

    // Render reasoning lines with dynamic styling
    for (i, line) in state.reasoning.iter().enumerate() {
        if area.y + i as u16 >= area.bottom() {
            break;
        }

        // Style based on content
        let style = if line.starts_with('✓') {
            Style::new().fg(Color::Green)
        } else if line.contains("Running") || line.contains("Generating") {
            Style::new().fg(Color::Yellow)
        } else if line.starts_with('◇') || line.starts_with('◆') {
            Style::new().fg(Color::Rgb(100, 100, 120))
        } else if line.starts_with("  ") {
            Style::new().fg(Color::Rgb(80, 80, 100))
        } else {
            // Spinner or other - use yellow for activity
            Style::new().fg(Color::Yellow)
        };

        buf.set_string(area.x + 2, area.y + i as u16, line, style);
    }
}

fn render_status(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let status_style = match state.status.as_str() {
        s if s.contains("Error") || s.contains("Unknown") => Style::new().fg(Color::Red),
        s if s.contains("Running") || s.contains("Streaming") || s.contains("Generating") => {
            Style::new().fg(Color::Yellow)
        },
        _ => Style::new().fg(Color::Green),
    };

    let bar = StatusBar::new()
        .style(Style::new().bg(Color::DarkGrey).fg(Color::White))
        .left([
            StatusSection::new("spec-ai").style(Style::new().fg(Color::Cyan).bold()),
            StatusSection::new("demo").style(Style::new().fg(Color::DarkGrey)),
        ])
        .center([StatusSection::new(&state.status).style(status_style)])
        .right([
            StatusSection::new(format!("msgs: {}", state.messages.len())),
            StatusSection::new(format!("tick: {}", state.tick)),
        ]);

    Widget::render(&bar, area, buf);
}

fn render_listen_overlay(state: &DemoState, area: Rect, buf: &mut Buffer) {
    if !state.listening && state.listen_log.is_empty() {
        return;
    }

    let max_width = area.width.min(48);
    let min_width = 24.min(area.width);
    let width = max_width.max(min_width);

    let content_lines = state.listen_log.len().max(1);
    let max_height = area.height.min(8);
    let height = ((content_lines as u16) + 2).min(max_height);

    let x = area
        .right()
        .saturating_sub(width)
        .saturating_sub(1)
        .max(area.x);
    let y = area.bottom().saturating_sub(height).max(area.y);
    let overlay_area = Rect::new(x, y, width, height);

    let title = if state.listening {
        "Listening (mock)"
    } else {
        "Recent audio"
    };

    let block = Block::bordered()
        .title(title)
        .border_style(Style::new().fg(Color::Cyan));
    let inner = block.inner(overlay_area);
    Widget::render(&block, overlay_area, buf);

    if inner.is_empty() {
        return;
    }

    let available_lines = inner.height as usize;
    let start = state.listen_log.len().saturating_sub(available_lines);
    for (i, line) in state.listen_log[start..].iter().enumerate() {
        let y_pos = inner.y + i as u16;
        if y_pos >= inner.bottom() {
            break;
        }
        let truncated = truncate(line, inner.width as usize);
        buf.set_string(inner.x, y_pos, &truncated, Style::new().fg(Color::White));
    }
}

fn render_onboarding(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let (title, help_text) = match state.onboarding.step {
        OnboardingStep::Provider => (
            "Setup • Step 1/3 • Pick a detected provider",
            "↑/↓ select • Enter continue",
        ),
        OnboardingStep::Model => (
            "Setup • Step 2/3 • Select chat/fast/embeddings/audio",
            "←/→ type • ↑/↓ model • Enter confirm • Esc back",
        ),
        OnboardingStep::Confirm => (
            "Setup • Step 3/3 • Confirm voice + tools + policy",
            "↑/↓ select • Space/Enter toggle • p: policy editor • Esc back",
        ),
    };

    let overlay = Overlay::new()
        .title(title)
        .border_color(Color::Cyan)
        .bg_color(Color::Rgb(10, 12, 18))
        .help_text(help_text)
        .dimensions(0.9, 0.82);

    let inner = overlay.render_frame(area, buf);
    if inner.is_empty() {
        return;
    }

    let chunks = Layout::vertical()
        .constraints([
            Constraint::Fixed(3),
            Constraint::Fill(1),
            Constraint::Fixed(2),
        ])
        .split(inner);

    render_onboarding_stepper(state, chunks[0], buf);

    match state.onboarding.step {
        OnboardingStep::Provider => render_provider_step(state, chunks[1], buf),
        OnboardingStep::Model => render_model_step(state, chunks[1], buf),
        OnboardingStep::Confirm => render_confirm_step(state, chunks[1], buf),
    }

    render_onboarding_footer(state, chunks[2], buf);
}

fn render_onboarding_stepper(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let steps = [
        ("1", "Provider", OnboardingStep::Provider),
        ("2", "Model", OnboardingStep::Model),
        ("3", "Confirm", OnboardingStep::Confirm),
    ];
    let current_idx = match state.onboarding.step {
        OnboardingStep::Provider => 0,
        OnboardingStep::Model => 1,
        OnboardingStep::Confirm => 2,
    };
    let columns = Layout::horizontal()
        .constraints([
            Constraint::Percentage(33),
            Constraint::Percentage(33),
            Constraint::Percentage(34),
        ])
        .split(area);

    for (i, (num, label, step)) in steps.iter().enumerate() {
        let seg = columns.get(i).copied().unwrap_or(area);
        let is_active = i == current_idx;
        let is_complete = i < current_idx;
        let marker = if is_complete {
            "✓"
        } else if is_active {
            "●"
        } else {
            "○"
        };
        let style = if is_active {
            Style::new().fg(Color::Cyan).bold()
        } else if is_complete {
            Style::new().fg(Color::Green)
        } else {
            Style::new().fg(Color::DarkGrey)
        };

        buf.set_string(seg.x + 2, seg.y + 1, marker, style);
        buf.set_string(seg.x + 5, seg.y + 1, &format!("{}. {}", num, label), style);

        if *step == OnboardingStep::Confirm {
            let summary_list: Vec<String> = state
                .onboarding
                .provider_kinds()
                .into_iter()
                .filter_map(|k| {
                    state
                        .onboarding
                        .model_for_kind(k)
                        .map(|m| format!("{}: {}", k.label(), m.name))
                })
                .collect();
            let summary = if summary_list.is_empty() {
                "select a model type".to_string()
            } else {
                summary_list.join(" | ")
            };
            buf.set_string(
                seg.right().saturating_sub(summary.len() as u16 + 2),
                seg.y + 1,
                &truncate(&summary, seg.width.saturating_sub(6) as usize),
                Style::new().fg(Color::DarkGrey),
            );
        }
    }
}

fn render_provider_step(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let mut y = area.y;
    for (i, provider) in state.onboarding.providers.iter().enumerate() {
        if y >= area.bottom() {
            break;
        }
        let selected = i == state.onboarding.selected_provider;
        let bg = if selected {
            Color::Rgb(32, 44, 64)
        } else {
            Color::Rgb(16, 18, 26)
        };
        for x in area.x..area.right() {
            if let Some(cell) = buf.get_mut(x, y) {
                cell.bg = bg;
                cell.symbol = " ".to_string();
            }
        }

        let detected = if provider.detected { "●" } else { "○" };
        buf.set_string(
            area.x + 1,
            y,
            detected,
            if provider.detected {
                Style::new().fg(Color::Green)
            } else {
                Style::new().fg(Color::DarkGrey)
            },
        );
        buf.set_string(
            area.x + 4,
            y,
            &truncate(
                &format!("{} ({})", provider.name, provider.region),
                area.width.saturating_sub(14) as usize,
            ),
            if selected {
                Style::new().fg(Color::White).bold()
            } else {
                Style::new().fg(Color::Cyan)
            },
        );
        let latency = format!("~{}ms", provider.latency_ms);
        buf.set_string(
            area.right().saturating_sub(latency.len() as u16 + 1),
            y,
            &latency,
            Style::new().fg(Color::DarkGrey),
        );
        y += 1;

        if y >= area.bottom() {
            break;
        }
        for x in area.x..area.right() {
            if let Some(cell) = buf.get_mut(x, y) {
                cell.bg = bg;
                cell.symbol = " ".to_string();
            }
        }
        let note = format!(
            "{} • {}",
            provider.note,
            if provider.detected {
                "ready"
            } else {
                "not yet verified"
            }
        );
        buf.set_string(
            area.x + 4,
            y,
            &truncate(&note, area.width.saturating_sub(6) as usize),
            Style::new().fg(Color::DarkGrey),
        );
        y = y.saturating_add(2);
    }
}

fn render_model_step(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let columns = Layout::horizontal()
        .constraints([
            Constraint::Percentage(22),
            Constraint::Percentage(45),
            Constraint::Percentage(33),
        ])
        .split(area);

    render_kind_column(state, columns[0], buf);
    render_model_list(state, columns[1], buf);
    render_model_metadata(state, columns[2], buf);
}

fn render_kind_column(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let block = Block::bordered()
        .title("Model types")
        .border_style(Style::new().fg(Color::Cyan));
    let inner = block.inner(area);
    Widget::render(&block, area, buf);

    if inner.is_empty() {
        return;
    }

    let kinds = state.onboarding.provider_kinds();
    if kinds.is_empty() {
        buf.set_string(
            inner.x + 1,
            inner.y,
            "No model types detected",
            Style::new().fg(Color::Red),
        );
        return;
    }

    for (i, kind) in kinds.iter().enumerate() {
        let y = inner.y + i as u16;
        if y >= inner.bottom() {
            break;
        }
        let selected = i == state.onboarding.selected_kind;
        let bg = if selected {
            Color::Rgb(32, 44, 64)
        } else {
            Color::Rgb(16, 18, 26)
        };

        for x in inner.x..inner.right() {
            if let Some(cell) = buf.get_mut(x, y) {
                cell.bg = bg;
                cell.symbol = " ".to_string();
            }
        }

        buf.set_string(
            inner.x + 1,
            y,
            if selected { "►" } else { " " },
            Style::new().fg(Color::Cyan),
        );
        buf.set_string(
            inner.x + 4,
            y,
            &truncate(kind.label(), inner.width.saturating_sub(6) as usize),
            if selected {
                Style::new().fg(Color::White).bold()
            } else {
                Style::new().fg(Color::White)
            },
        );
    }

    if let Some(kind) = state.onboarding.current_kind() {
        let detail_y = inner.y + kinds.len() as u16 + 1;
        if detail_y < inner.bottom() {
            buf.set_string(
                inner.x + 1,
                detail_y,
                &truncate(kind.detail(), inner.width.saturating_sub(2) as usize),
                Style::new().fg(Color::DarkGrey),
            );
        }
    }
}

fn render_model_list(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let models = state.onboarding.models_for_current();
    let block = Block::bordered()
        .title(format!(
            "Models ({})",
            state.onboarding.current_kind_label()
        ))
        .border_style(Style::new().fg(Color::Cyan));
    let inner = block.inner(area);
    Widget::render(&block, area, buf);

    if inner.is_empty() {
        return;
    }

    if models.is_empty() {
        buf.set_string(
            inner.x + 1,
            inner.y,
            "No models detected for this type",
            Style::new().fg(Color::Red),
        );
        return;
    }

    let mut y = inner.y;
    let kind = state.onboarding.current_kind();
    let selected_idx = kind
        .and_then(|k| state.onboarding.selected_models.get(&k).copied())
        .unwrap_or(0);

    for (idx, model) in models.iter().enumerate() {
        if y >= inner.bottom() {
            break;
        }
        let selected = idx == selected_idx;
        let bg = if selected {
            Color::Rgb(32, 44, 64)
        } else {
            Color::Rgb(16, 18, 26)
        };
        for x in inner.x..inner.right() {
            if let Some(cell) = buf.get_mut(x, y) {
                cell.bg = bg;
                cell.symbol = " ".to_string();
            }
        }
        buf.set_string(
            inner.x + 1,
            y,
            if selected { "►" } else { " " },
            Style::new().fg(Color::Cyan),
        );
        buf.set_string(
            inner.x + 4,
            y,
            &truncate(&model.name, inner.width.saturating_sub(6) as usize),
            if selected {
                Style::new().fg(Color::White).bold()
            } else {
                Style::new().fg(Color::White)
            },
        );
        y += 1;

        if y >= inner.bottom() {
            break;
        }
        for x in inner.x..inner.right() {
            if let Some(cell) = buf.get_mut(x, y) {
                cell.bg = bg;
                cell.symbol = " ".to_string();
            }
        }
        let meta = format!("{} • {}", model.context_window, model.modalities);
        buf.set_string(
            inner.x + 4,
            y,
            &truncate(&meta, inner.width.saturating_sub(6) as usize),
            Style::new().fg(Color::DarkGrey),
        );
        y = y.saturating_add(2);
    }
}

fn render_model_metadata(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let block = Block::bordered()
        .title("Model details")
        .border_style(Style::new().fg(Color::Cyan));
    let inner = block.inner(area);
    Widget::render(&block, area, buf);

    if inner.is_empty() {
        return;
    }

    if let Some(model) = state.onboarding.current_model() {
        let lines = [
            format!("Provider: {}", model.provider),
            format!("Type: {}", model.kind.label()),
            format!("Context: {}", model.context_window),
            format!("Modalities: {}", model.modalities),
            format!("Pricing: {}", model.pricing),
            format!("Latency: {}", model.latency),
            format!("Highlights: {}", model.highlights),
        ];
        for (i, line) in lines.iter().enumerate() {
            let y = inner.y + i as u16;
            if y >= inner.bottom() {
                break;
            }
            buf.set_string(
                inner.x + 1,
                y,
                &truncate(line, inner.width.saturating_sub(2) as usize),
                if i == 0 {
                    Style::new().fg(Color::Cyan)
                } else {
                    Style::new().fg(Color::White)
                },
            );
        }

        let summary_list: Vec<String> = state
            .onboarding
            .provider_kinds()
            .into_iter()
            .filter_map(|k| {
                state
                    .onboarding
                    .model_for_kind(k)
                    .map(|m| format!("{}: {}", k.label(), m.name))
            })
            .collect();
        let summary = if summary_list.is_empty() {
            "Select chat + embeddings + rerank".to_string()
        } else {
            summary_list.join(" | ")
        };
        let summary_y = inner.y + lines.len() as u16 + 1;
        if summary_y < inner.bottom() {
            buf.set_string(
                inner.x + 1,
                summary_y,
                &truncate(
                    &format!("Selections: {}", summary),
                    inner.width.saturating_sub(2) as usize,
                ),
                Style::new().fg(Color::DarkGrey),
            );
        }
    } else {
        buf.set_string(
            inner.x + 1,
            inner.y,
            "No model selected",
            Style::new().fg(Color::DarkGrey),
        );
    }
}

fn render_confirm_step(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let sections = Layout::vertical()
        .constraints([Constraint::Fixed(3), Constraint::Fill(1)])
        .split(area);

    let provider = state
        .onboarding
        .current_provider()
        .map(|p| p.name.as_str())
        .unwrap_or("provider");
    let selections: Vec<String> = state
        .onboarding
        .provider_kinds()
        .into_iter()
        .filter_map(|k| {
            state
                .onboarding
                .model_for_kind(k)
                .map(|m| format!("{}: {}", k.label(), m.name))
        })
        .collect();
    let model_summary = if selections.is_empty() {
        "no models selected".to_string()
    } else {
        selections.join(" | ")
    };

    buf.set_string(
        sections[0].x,
        sections[0].y,
        &truncate(
            &format!("Provider: {}  •  Models: {}", provider, model_summary),
            sections[0].width as usize,
        ),
        Style::new().fg(Color::Cyan),
    );
    buf.set_string(
        sections[0].x,
        sections[0].y + 1,
        &truncate(
            "Toggle voice and tool policy before starting. ←/→ changes type.",
            sections[0].width as usize,
        ),
        Style::new().fg(Color::DarkGrey),
    );

    let mut y = sections[1].y;

    let policy_editor_message = format!(
        "{} (press p to open editor)",
        state.onboarding.policy_mode.description()
    );

    let confirm_rows = vec![
        (
            0,
            format!(
                "Voice responses: {}",
                if state.onboarding.voice_enabled {
                    "on"
                } else {
                    "off"
                }
            ),
            "Space to toggle voice playback",
        ),
        (
            1,
            format!(
                "Tools: {}",
                truncate(
                    &state.onboarding.selected_tools.join(", "),
                    sections[1].width.saturating_sub(12) as usize
                )
            ),
            "Toggle file_write in the allowed list",
        ),
        (
            2,
            format!("Policy: {}", state.onboarding.policy_mode.label()),
            &policy_editor_message,
        ),
        (3, "Start session".to_string(), "Enter to begin chatting"),
    ];

    for (idx, label, help) in confirm_rows {
        if y >= sections[1].bottom() {
            break;
        }
        let selected = idx == state.onboarding.confirm_cursor;
        let bg = if selected {
            Color::Rgb(32, 44, 64)
        } else {
            Color::Rgb(16, 18, 26)
        };
        for x in sections[1].x..sections[1].right() {
            if let Some(cell) = buf.get_mut(x, y) {
                cell.bg = bg;
                cell.symbol = " ".to_string();
            }
        }
        buf.set_string(
            sections[1].x + 1,
            y,
            if selected { "●" } else { "○" },
            if selected {
                Style::new().fg(Color::Cyan)
            } else {
                Style::new().fg(Color::DarkGrey)
            },
        );
        buf.set_string(
            sections[1].x + 4,
            y,
            &truncate(&label, sections[1].width.saturating_sub(6) as usize),
            if selected {
                Style::new().fg(Color::White).bold()
            } else {
                Style::new().fg(Color::White)
            },
        );
        y += 1;

        if y >= sections[1].bottom() {
            break;
        }
        for x in sections[1].x..sections[1].right() {
            if let Some(cell) = buf.get_mut(x, y) {
                cell.bg = bg;
                cell.symbol = " ".to_string();
            }
        }
        buf.set_string(
            sections[1].x + 4,
            y,
            &truncate(help, sections[1].width.saturating_sub(6) as usize),
            Style::new().fg(Color::DarkGrey),
        );
        y = y.saturating_add(1);
    }
}

fn render_onboarding_footer(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let provider_count = state.onboarding.providers.len();
    let model_count = state.onboarding.model_count_for_provider();
    let summary = match state.onboarding.step {
        OnboardingStep::Provider => format!("Detected {} provider(s) in config", provider_count),
        OnboardingStep::Model => {
            format!("{} model(s) across chat/fast/embeddings/audio", model_count)
        },
        OnboardingStep::Confirm => "Press Enter to lock settings and start".to_string(),
    };

    buf.set_string(
        area.x,
        area.y,
        &truncate(&summary, area.width as usize),
        Style::new().fg(Color::DarkGrey),
    );
    buf.set_string(
        area.x,
        area.y + 1,
        match state.onboarding.step {
            OnboardingStep::Provider => "Tip: providers marked ● were auto-detected",
            OnboardingStep::Model => "Tip: ←/→ switches type; highlight to inspect latency",
            OnboardingStep::Confirm => "Tip: space toggles the selected row",
        },
        Style::new().fg(Color::DarkGrey),
    );
}

fn render_policy_modal(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let overlay = Overlay::new()
        .title("Policy editor")
        .border_color(Color::Magenta)
        .bg_color(Color::Rgb(12, 10, 16))
        .help_text("←/→ or space: switch policy • t: toggle file_write • Enter/Esc: close")
        .dimensions(0.55, 0.40);

    let inner = overlay.render_frame(area, buf);
    if inner.is_empty() {
        return;
    }

    let rows = [
        format!("Mode: {}", state.onboarding.policy_mode.label()),
        format!(
            "Description: {}",
            truncate(
                state.onboarding.policy_mode.description(),
                inner.width as usize - 4
            )
        ),
        format!(
            "Tools: {}",
            truncate(
                &state.onboarding.selected_tools.join(", "),
                inner.width.saturating_sub(8) as usize
            )
        ),
    ];

    for (i, row) in rows.iter().enumerate() {
        let y = inner.y + i as u16;
        if y >= inner.bottom() {
            break;
        }
        buf.set_string(inner.x + 2, y, row, Style::new().fg(Color::White));
    }

    let hint_y = inner.y + rows.len() as u16 + 1;
    if hint_y < inner.bottom() {
        buf.set_string(
            inner.x + 2,
            hint_y,
            "Use policy editor to tweak allowances before starting.",
            Style::new().fg(Color::DarkGrey),
        );
    }
}

fn render_process_overlay(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let running = state
        .processes
        .iter()
        .filter(|p| p.status == ProcessStatus::Running)
        .count();
    let overlay = Overlay::new()
        .title(format!("Agent Processes ({} running)", running))
        .border_color(Color::Cyan)
        .bg_color(Color::Rgb(15, 15, 25))
        .help_text("Enter: logs │ s: stop/cont │ x: kill │ d: remove │ Esc: close")
        .dimensions(0.75, 0.65);

    let inner = overlay.render_frame(area, buf);
    let inner_x = inner.x;
    let inner_width = inner.width as usize;
    let mut y = inner.y;

    // Header row
    buf.set_string(inner_x, y, "PID", Style::new().fg(Color::DarkGrey).bold());
    buf.set_string(
        inner_x + 8,
        y,
        "AGENT",
        Style::new().fg(Color::DarkGrey).bold(),
    );
    buf.set_string(
        inner_x + 22,
        y,
        "COMMAND",
        Style::new().fg(Color::DarkGrey).bold(),
    );
    buf.set_string(
        inner.right() - 8,
        y,
        "TIME",
        Style::new().fg(Color::DarkGrey).bold(),
    );
    y += 1;

    // Separator
    for x in inner_x..inner.right() {
        buf.set_string(x, y, "─", Style::new().fg(Color::Rgb(40, 40, 50)));
    }
    y += 1;

    if state.processes.is_empty() {
        buf.set_string(
            inner_x,
            y,
            "No agent processes running",
            Style::new().fg(Color::DarkGrey),
        );
    } else {
        for (i, proc) in state.processes.iter().enumerate() {
            if y >= inner.bottom() {
                break;
            }
            let is_selected = i == state.selected_process;
            let bg = if is_selected {
                Color::Rgb(35, 35, 55)
            } else {
                Color::Rgb(15, 15, 25)
            };

            for x in inner_x..inner.right() {
                if let Some(cell) = buf.get_mut(x, y) {
                    cell.bg = bg;
                    cell.symbol = " ".to_string();
                }
            }

            let (icon, icon_color) = proc.status_icon();
            buf.set_string(inner_x, y, icon, Style::new().fg(icon_color));
            buf.set_string(
                inner_x + 2,
                y,
                &format!("{}", proc.pid),
                if is_selected {
                    Style::new().fg(Color::White).bold()
                } else {
                    Style::new().fg(Color::White)
                },
            );
            buf.set_string(
                inner_x + 8,
                y,
                &proc.agent.chars().take(12).collect::<String>(),
                Style::new().fg(Color::Magenta),
            );
            buf.set_string(
                inner_x + 22,
                y,
                &truncate(&proc.command, inner_width.saturating_sub(35)),
                if is_selected {
                    Style::new().fg(Color::Cyan)
                } else {
                    Style::new().fg(Color::White)
                },
            );
            let elapsed = proc.elapsed_display();
            buf.set_string(
                inner.right() - elapsed.len() as u16,
                y,
                &elapsed,
                Style::new().fg(Color::DarkGrey),
            );
            y += 1;

            if is_selected && !proc.output_lines.is_empty() {
                for x in inner_x..inner.right() {
                    if let Some(cell) = buf.get_mut(x, y) {
                        cell.bg = Color::Rgb(25, 25, 35);
                        cell.symbol = " ".to_string();
                    }
                }
                let last_line = proc.output_lines.last().unwrap();
                buf.set_string(
                    inner_x + 2,
                    y,
                    &format!(
                        "└─ {}",
                        &last_line.chars().take(inner_width - 4).collect::<String>()
                    ),
                    Style::new().fg(Color::DarkGrey),
                );
                y += 1;
            }
        }
    }
}

fn render_history_overlay(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let overlay = Overlay::new()
        .title("Session History")
        .border_color(Color::Magenta)
        .help_text("Enter: switch session | Esc: close")
        .dimensions(0.6, 0.6);

    let inner = overlay.render_frame(area, buf);
    let inner_x = inner.x;
    let inner_width = inner.width as usize;
    let mut y = inner.y;

    for (i, session) in state.sessions.iter().enumerate() {
        if y >= inner.bottom() {
            break;
        }
        let is_selected = i == state.selected_session;
        let is_current = i == state.current_session;
        let bg = if is_selected {
            Color::Rgb(40, 40, 60)
        } else {
            Color::Rgb(20, 20, 30)
        };

        for x in inner_x..inner.right() {
            if let Some(cell) = buf.get_mut(x, y) {
                cell.bg = bg;
                cell.symbol = " ".to_string();
            }
        }

        buf.set_string(
            inner_x,
            y,
            if is_current { "●" } else { "○" },
            if is_current {
                Style::new().fg(Color::Green)
            } else {
                Style::new().fg(Color::DarkGrey)
            },
        );
        buf.set_string(
            inner_x + 2,
            y,
            &session.title,
            if is_selected {
                Style::new().fg(Color::White).bold()
            } else if is_current {
                Style::new().fg(Color::Green)
            } else {
                Style::new().fg(Color::White)
            },
        );
        buf.set_string(
            inner.right() - session.timestamp.len() as u16,
            y,
            &session.timestamp,
            Style::new().fg(Color::DarkGrey),
        );
        y += 1;

        if y < inner.bottom() {
            for x in inner_x..inner.right() {
                if let Some(cell) = buf.get_mut(x, y) {
                    cell.bg = bg;
                    cell.symbol = " ".to_string();
                }
            }
            buf.set_string(
                inner_x + 2,
                y,
                &session
                    .preview
                    .chars()
                    .take(inner_width - 15)
                    .collect::<String>(),
                Style::new().fg(Color::DarkGrey),
            );
            let msg_count = if i == 0 {
                format!("{} msgs", state.messages.len())
            } else {
                format!("{} msgs", session.message_count)
            };
            buf.set_string(
                inner.right() - msg_count.len() as u16,
                y,
                &msg_count,
                Style::new().fg(Color::DarkGrey),
            );
            y += 2;
        }
    }
}

fn render_log_overlay(state: &DemoState, area: Rect, buf: &mut Buffer) {
    let proc_idx = match state.viewing_logs {
        Some(idx) => idx,
        None => return,
    };
    let proc = match state.processes.get(proc_idx) {
        Some(p) => p,
        None => return,
    };

    let (status_icon, status_color) = proc.status_icon();
    let overlay = Overlay::new()
        .title(format!(
            "{} PID {} │ {} │ {}",
            status_icon,
            proc.pid,
            proc.agent,
            truncate(&proc.command, 40)
        ))
        .border_color(Color::Green)
        .bg_color(Color::Rgb(10, 10, 15))
        .help_text("↑/k: up │ ↓/j: down │ g/G: top/bottom │ Esc/q: close")
        .dimensions(0.85, 0.80);

    let inner = overlay.render_frame(area, buf);
    let inner_x = inner.x;
    let inner_width = inner.width as usize;
    let inner_height = inner.height as usize;

    let total_lines = proc.output_lines.len();
    let visible_lines = inner_height;
    let max_scroll = total_lines.saturating_sub(visible_lines);
    let scroll = state.log_scroll.min(max_scroll);
    let start = total_lines.saturating_sub(visible_lines + scroll);
    let end = (start + visible_lines).min(total_lines);

    for (i, line_idx) in (start..end).enumerate() {
        let render_y = inner.y + i as u16;
        if render_y >= inner.bottom() {
            break;
        }
        let log_line = &proc.output_lines[line_idx];
        let style = if log_line.contains("error") || log_line.contains("Error") {
            Style::new().fg(Color::Red)
        } else if log_line.contains("warn") || log_line.contains("WARN") {
            Style::new().fg(Color::Yellow)
        } else if log_line.contains("✓") || log_line.contains("ok") || log_line.contains("Ready")
        {
            Style::new().fg(Color::Green)
        } else if log_line.starts_with("   ") {
            Style::new().fg(Color::DarkGrey)
        } else {
            Style::new().fg(Color::White)
        };
        buf.set_string(
            inner_x,
            render_y,
            &format!("{:>4} ", line_idx + 1),
            Style::new().fg(Color::Rgb(60, 60, 70)),
        );
        buf.set_string(
            inner_x + 5,
            render_y,
            &log_line
                .chars()
                .take(inner_width.saturating_sub(6))
                .collect::<String>(),
            style,
        );
    }

    if total_lines > visible_lines {
        let scrollbar_height = inner_height.saturating_sub(2) as u16;
        let thumb_pos = if scrollbar_height > 0 {
            ((start as u32 * scrollbar_height as u32) / total_lines.max(1) as u32) as u16
        } else {
            0
        };
        for i in 0..scrollbar_height {
            buf.set_string(
                inner.right() - 1,
                inner.y + i,
                if i == thumb_pos { "█" } else { "░" },
                Style::new().fg(Color::Rgb(60, 60, 70)),
            );
        }
    }

    let status_text = match proc.status {
        ProcessStatus::Running => "● LIVE",
        ProcessStatus::Stopped => "◉ PAUSED",
        ProcessStatus::Completed => "✓ DONE",
        ProcessStatus::Failed => "✗ FAILED",
    };
    let overlay_area = overlay.area(area);
    buf.set_string(
        overlay_area.right() - 3 - status_text.len() as u16,
        overlay_area.bottom() - 2,
        status_text,
        Style::new().fg(status_color),
    );
}
