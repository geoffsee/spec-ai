//! Layer 3: Ratatui renderer.
//!
//! Vendored from `geoffsee/muxox` (`crates/tui-bridge/src/render.rs`, MIT License) and extended
//! to render [`RichPanelNode`], [`EditorBoxNode`] (with floating [`SlashPopupNode`]), and
//! [`StatusLineNode`].
//!
//! Pure function that walks a [`ViewNode`] tree and paints it onto a `ratatui::Frame`.

use crate::view::*;
use ratatui::Frame;
use ratatui::layout::{Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Recursively render a view tree into a ratatui frame.
pub fn render_view(f: &mut Frame, area: Rect, node: &ViewNode) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    match node {
        ViewNode::Row(row) => render_layout(
            f,
            area,
            Direction::Horizontal,
            &row.constraints,
            &row.children,
        ),
        ViewNode::Column(col) => render_layout(
            f,
            area,
            Direction::Vertical,
            &col.constraints,
            &col.children,
        ),
        ViewNode::StyledList(list) => render_styled_list(f, area, list),
        ViewNode::Text(text) => render_text(f, area, text),
        ViewNode::InputBar(input) => render_input_bar(f, area, input),
        ViewNode::HelpBar(help) => render_help_bar(f, area, help),
        ViewNode::RichPanel(panel) => render_rich_panel(f, area, panel),
        ViewNode::EditorBox(editor) => render_editor_box(f, area, editor),
        ViewNode::StatusLine(status) => render_status_line(f, area, status),
        ViewNode::Notice(text) => f.render_widget(
            Paragraph::new(text.as_str()).style(Style::default().fg(Color::Yellow)),
            area,
        ),
        ViewNode::Empty => {},
    }
}

fn render_layout(
    f: &mut Frame,
    area: Rect,
    direction: Direction,
    constraints: &[ratatui::layout::Constraint],
    children: &[ViewNode],
) {
    let chunks = Layout::default()
        .direction(direction)
        .constraints(constraints)
        .split(area);
    for (i, child) in children.iter().enumerate() {
        if let Some(&chunk) = chunks.get(i) {
            render_view(f, chunk, child);
        }
    }
}

fn render_styled_list(f: &mut Frame, area: Rect, list: &StyledListNode) {
    let items: Vec<ListItem> = list
        .items
        .iter()
        .map(|(text, color)| ListItem::new(text.clone()).style(Style::default().fg(*color)))
        .collect();
    let widget = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(list.title.clone()),
        )
        .highlight_style(
            Style::default()
                .bg(ratatui::style::Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");
    let mut state = ratatui::widgets::ListState::default();
    state.select(Some(list.selected));
    f.render_stateful_widget(widget, area, &mut state);
}

fn render_text(f: &mut Frame, area: Rect, text: &TextNode) {
    let num_lines = text.lines.len();
    let display_height = area.height.saturating_sub(2) as usize;
    let scroll_pos = if num_lines > display_height {
        (num_lines - display_height).saturating_sub(text.scroll as usize)
    } else {
        0
    };
    let p = Paragraph::new(text.lines.clone())
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(text.title.clone()),
        )
        .wrap(Wrap { trim: false })
        .scroll((scroll_pos as u16, 0));
    f.render_widget(p, area);
}

fn render_help_bar(f: &mut Frame, area: Rect, help: &HelpBarNode) {
    let mut spans = Vec::new();
    for (i, (key, label)) in help.bindings.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(
            format!(" {key} "),
            Style::default().fg(Color::Black).bg(Color::DarkGray),
        ));
        spans.push(Span::styled(
            format!(" {label}"),
            Style::default().fg(Color::DarkGray),
        ));
    }
    let line = Line::from(spans);
    let p = Paragraph::new(line);
    f.render_widget(p, area);
}

fn render_input_bar(f: &mut Frame, area: Rect, input: &InputBarNode) {
    let p = Paragraph::new(input.text.as_str()).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow))
            .title(input.title.clone()),
    );
    f.render_widget(p, area);
}

fn render_rich_panel(f: &mut Frame, area: Rect, panel: &RichPanelNode) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(panel.border_style)
        .title(panel.title.clone());
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let visible_height = inner.height as usize;
    let total_lines = panel.lines.len();
    let start = match panel.scroll_from_bottom {
        Some(scroll) => {
            let scroll = scroll as usize;
            if total_lines > visible_height + scroll {
                total_lines - visible_height - scroll
            } else {
                0
            }
        },
        None => 0,
    };
    let end = (start + visible_height).min(total_lines);

    let has_scrollbar = panel.show_scrollbar && total_lines > visible_height && inner.width > 1;
    let text_area = if has_scrollbar {
        Rect::new(inner.x, inner.y, inner.width - 1, inner.height)
    } else {
        inner
    };

    let visible_lines: Vec<Line<'static>> = panel.lines[start..end].to_vec();
    f.render_widget(Paragraph::new(visible_lines), text_area);

    if has_scrollbar {
        let scrollbar_height = inner.height.saturating_sub(1);
        let thumb_pos = if total_lines > 0 {
            ((start as u32 * scrollbar_height as u32) / total_lines as u32) as u16
        } else {
            0
        };
        let buf = f.buffer_mut();
        let x = inner.right().saturating_sub(1);
        for dy in 0..scrollbar_height {
            let symbol = if dy == thumb_pos { "█" } else { "░" };
            if let Some(cell) = buf.cell_mut((x, inner.y + dy)) {
                cell.set_symbol(symbol);
                cell.set_style(Style::default().fg(Color::DarkGray));
            }
        }
    }
}

struct WrappedChar {
    ch: char,
    byte_pos: usize,
    line: usize,
    col: usize,
}

fn render_editor_box(f: &mut Frame, area: Rect, editor: &EditorBoxNode) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(editor.border_style)
        .title(editor.title.clone());
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    // Row 0: inline keybinding hint
    let hint_area = Rect::new(inner.x, inner.y, inner.width, 1);
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            editor.help_text.clone(),
            Style::default().fg(Color::DarkGray),
        ))),
        hint_area,
    );

    if inner.height < 2 {
        return;
    }

    // Row 1..: prompt prefix + editable text canvas
    let prefix_width = UnicodeWidthStr::width(editor.prompt_prefix.as_str()) as u16;
    if prefix_width > 0 && inner.width > prefix_width {
        let prefix_area = Rect::new(inner.x, inner.y + 1, prefix_width, 1);
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                editor.prompt_prefix.clone(),
                Style::default().fg(Color::Green),
            ))),
            prefix_area,
        );
    }

    let editor_area = Rect::new(
        inner.x.saturating_add(prefix_width),
        inner.y + 1,
        inner.width.saturating_sub(prefix_width),
        inner.height.saturating_sub(1),
    );
    paint_editor_canvas(f, editor_area, editor);

    if let Some(popup) = &editor.slash_popup {
        render_slash_popup(f, area, editor_area.x, popup);
    }
}

fn paint_editor_canvas(f: &mut Frame, area: Rect, editor: &EditorBoxNode) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = area.width as usize;
    let height = area.height as usize;
    let cursor_style = Style::default().bg(Color::White).fg(Color::Black);
    let selection_style = Style::default().bg(Color::Blue).fg(Color::White);
    let base_style = Style::default().fg(Color::White);

    let buf = f.buffer_mut();

    if editor.text.is_empty() {
        let mut col = 0u16;
        for ch in editor.placeholder.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(1) as u16;
            if col + cw > area.width {
                break;
            }
            if let Some(cell) = buf.cell_mut((area.x + col, area.y)) {
                let mut buf_char = [0u8; 4];
                cell.set_symbol(ch.encode_utf8(&mut buf_char));
                cell.set_style(Style::default().fg(Color::DarkGray));
            }
            col += cw;
        }
        if editor.focused
            && let Some(cell) = buf.cell_mut((area.x, area.y))
        {
            if editor.placeholder.is_empty() {
                cell.set_symbol(" ");
            }
            cell.set_style(cursor_style);
        }
        return;
    }

    let mut wrapped: Vec<WrappedChar> = Vec::new();
    let mut line = 0usize;
    let mut col = 0usize;
    let mut cursor_line = 0usize;
    let mut cursor_col = 0usize;

    for (byte_pos, ch) in editor.text.char_indices() {
        if ch == '\n' {
            if byte_pos == editor.cursor_byte {
                cursor_line = line;
                cursor_col = col;
            }
            line += 1;
            col = 0;
            continue;
        }
        let cw = UnicodeWidthChar::width(ch).unwrap_or(1);
        if col + cw > width && col > 0 {
            line += 1;
            col = 0;
        }
        if byte_pos == editor.cursor_byte {
            cursor_line = line;
            cursor_col = col;
        }
        wrapped.push(WrappedChar {
            ch,
            byte_pos,
            line,
            col,
        });
        col += cw;
    }

    if editor.cursor_byte >= editor.text.len() {
        cursor_line = line;
        cursor_col = col;
        if cursor_col >= width {
            cursor_line += 1;
            cursor_col = 0;
        }
    }

    let scroll = if cursor_line >= height {
        cursor_line - height + 1
    } else {
        0
    };

    for wc in &wrapped {
        if wc.line < scroll {
            continue;
        }
        let screen_line = wc.line - scroll;
        if screen_line >= height {
            break;
        }
        let x = area.x + wc.col as u16;
        let y = area.y + screen_line as u16;
        let is_selected = editor
            .selection
            .is_some_and(|(start, end)| wc.byte_pos >= start && wc.byte_pos < end);
        let is_cursor = wc.byte_pos == editor.cursor_byte;

        let style = if editor.focused && is_cursor && editor.selection.is_none() {
            cursor_style
        } else if is_selected {
            selection_style
        } else {
            base_style
        };

        if let Some(cell) = buf.cell_mut((x, y)) {
            let mut buf_char = [0u8; 4];
            let symbol = if wc.ch.is_control() { ' ' } else { wc.ch };
            cell.set_symbol(symbol.encode_utf8(&mut buf_char));
            cell.set_style(style);
        }
    }

    if editor.focused
        && editor.selection.is_none()
        && (editor.cursor_byte >= editor.text.len()
            || editor.text[editor.cursor_byte..].starts_with('\n'))
        && cursor_line >= scroll
        && cursor_line < scroll + height
    {
        let x = area.x + cursor_col as u16;
        let y = area.y + (cursor_line - scroll) as u16;
        if x < area.right()
            && let Some(cell) = buf.cell_mut((x, y))
        {
            cell.set_symbol(" ");
            cell.set_style(cursor_style);
        }
    }
}

fn render_slash_popup(f: &mut Frame, input_area: Rect, anchor_x: u16, popup: &SlashPopupNode) {
    if popup.items.is_empty() {
        return;
    }
    let frame_area = f.area();
    let max_vis = popup.max_visible.max(1);
    let item_count = popup.items.len().min(max_vis);
    let menu_height = (item_count as u16 + 2).min(frame_area.height);
    if menu_height < 3 {
        return;
    }

    let visible_rows = (menu_height as usize - 2).max(1);
    let selected = popup.selected.min(popup.items.len() - 1);
    let scroll = if selected >= visible_rows {
        selected + 1 - visible_rows
    } else {
        0
    };

    let max_name = popup.items.iter().map(|i| i.name.len()).max().unwrap_or(0);
    let max_desc = popup
        .items
        .iter()
        .map(|i| i.description.len())
        .max()
        .unwrap_or(0);
    let avail_width = frame_area.right().saturating_sub(anchor_x);
    if avail_width < 8 {
        return;
    }
    let desired_width = (max_name + max_desc + 8).min(54) as u16;
    let menu_width = desired_width.min(avail_width);
    let menu_y = input_area.y.saturating_sub(menu_height).max(frame_area.y);
    let popup_rect = Rect::new(anchor_x, menu_y, menu_width, menu_height);

    f.render_widget(Clear, popup_rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(" Commands ");
    let inner = block.inner(popup_rect);
    f.render_widget(block, popup_rect);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(item_count);
    for (offset, item) in popup
        .items
        .iter()
        .skip(scroll)
        .take(inner.height as usize)
        .enumerate()
    {
        let idx = scroll + offset;
        let is_sel = idx == selected;
        let name_col = format!("/{:<width$}", item.name, width = max_name + 1);
        if is_sel {
            let sel_style = Style::default().bg(Color::Blue).fg(Color::White);
            let padded = format!(
                "{:<width$}",
                format!("{}{}", name_col, item.description),
                width = inner.width as usize
            );
            lines.push(Line::from(Span::styled(
                padded,
                sel_style.add_modifier(Modifier::BOLD),
            )));
        } else {
            lines.push(Line::from(vec![
                Span::styled(
                    name_col,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(item.description.clone(), Style::default().fg(Color::Gray)),
            ]));
        }
    }
    f.render_widget(Paragraph::new(lines), inner);
}

fn render_status_line(f: &mut Frame, area: Rect, status: &StatusLineNode) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let y = area.y;
    let buf = f.buffer_mut();

    // Fill background bar across the entire row.
    for x in area.x..area.right() {
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol(" ");
            cell.set_style(status.base_style);
        }
    }

    let sep_width = UnicodeWidthStr::width(status.separator.as_str());
    let group_width = |items: &[StatusItem]| -> usize {
        if items.is_empty() {
            0
        } else {
            items
                .iter()
                .map(|i| UnicodeWidthStr::width(i.content.as_str()))
                .sum::<usize>()
                + sep_width * items.len().saturating_sub(1)
        }
    };

    // Left group always takes priority (carries approval prompts and error messages).
    let left_end = write_status_group(
        buf,
        y,
        &status.left,
        &status.separator,
        status.base_style,
        area.x,
        area.right(),
    );
    let gap = 1u16;

    let mut right = status.right.as_slice();
    while !right.is_empty()
        && left_end.saturating_add(gap) + group_width(right) as u16 > area.right()
    {
        right = &right[1..];
    }
    let right_x = area.right().saturating_sub(group_width(right) as u16);
    if !right.is_empty() {
        write_status_group(
            buf,
            y,
            right,
            &status.separator,
            status.base_style,
            right_x,
            area.right(),
        );
    }

    let center_w = group_width(&status.center) as u16;
    let center_x = area.x + area.width.saturating_sub(center_w) / 2;
    let right_start = if right.is_empty() {
        area.right()
    } else {
        right_x
    };
    if center_w > 0
        && center_x >= left_end.saturating_add(gap)
        && center_x.saturating_add(center_w).saturating_add(gap) <= right_start
    {
        write_status_group(
            buf,
            y,
            &status.center,
            &status.separator,
            status.base_style,
            center_x,
            right_start,
        );
    }
}

fn write_status_group(
    buf: &mut ratatui::buffer::Buffer,
    y: u16,
    items: &[StatusItem],
    separator: &str,
    base_style: Style,
    start_x: u16,
    max_x: u16,
) -> u16 {
    let mut cur_x = start_x;
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            let (next_x, fits) = write_status_segment(buf, y, cur_x, max_x, separator, base_style);
            cur_x = next_x;
            if !fits {
                return cur_x;
            }
        }
        let combined = base_style.patch(item.style);
        let (next_x, fits) = write_status_segment(buf, y, cur_x, max_x, &item.content, combined);
        cur_x = next_x;
        if !fits {
            return cur_x;
        }
    }
    cur_x
}

fn write_status_segment(
    buf: &mut ratatui::buffer::Buffer,
    y: u16,
    mut cur_x: u16,
    max_x: u16,
    text: &str,
    style: Style,
) -> (u16, bool) {
    for ch in text.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(1) as u16;
        if cur_x + cw > max_x {
            return (cur_x, false);
        }
        if let Some(cell) = buf.cell_mut((cur_x, y)) {
            let mut b = [0u8; 4];
            let symbol = if ch.is_control() { ' ' } else { ch };
            cell.set_symbol(symbol.encode_utf8(&mut b));
            cell.set_style(style);
        }
        cur_x += cw;
    }
    (cur_x, true)
}
