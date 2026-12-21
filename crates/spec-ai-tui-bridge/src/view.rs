//! Layer 2: Terminal view model.
//!
//! Vendored from `geoffsee/muxox` (`crates/tui-bridge/src/view.rs`, MIT License) and extended
//! with rich scrollable panels, multi-line editor boxes, floating slash-command popups, and
//! three-zone status lines.
//!
//! A small enum tree that sits between Dioxus component state and Ratatui rendering.
//! Components produce `ViewNode` trees; the renderer consumes them.

use ratatui::layout::Constraint;
use ratatui::style::{Color, Style};
use ratatui::text::Line;

/// A terminal-native node in the view tree.
#[derive(Clone, Debug)]
pub enum ViewNode {
    Notice(String),
    Row(RowNode),
    Column(ColumnNode),
    StyledList(StyledListNode),
    Text(TextNode),
    InputBar(InputBarNode),
    HelpBar(HelpBarNode),
    RichPanel(RichPanelNode),
    EditorBox(EditorBoxNode),
    StatusLine(StatusLineNode),
    Empty,
}

#[derive(Clone, Debug)]
pub struct RowNode {
    pub children: Vec<ViewNode>,
    pub constraints: Vec<Constraint>,
}

#[derive(Clone, Debug)]
pub struct ColumnNode {
    pub children: Vec<ViewNode>,
    pub constraints: Vec<Constraint>,
}

#[derive(Clone, Debug)]
pub struct StyledListNode {
    pub title: String,
    pub items: Vec<(String, Color)>,
    pub selected: usize,
}

#[derive(Clone, Debug)]
pub struct TextNode {
    pub title: String,
    pub lines: Vec<Line<'static>>,
    pub scroll: u16,
}

#[derive(Clone, Debug)]
pub struct InputBarNode {
    pub title: String,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct HelpBarNode {
    /// Key-label pairs, e.g. `[("q", "Quit"), ("↑↓", "Navigate")]`.
    pub bindings: Vec<(String, String)>,
}

/// Bordered panel of pre-styled `Line`s with optional bottom-anchored scrolling and scrollbar.
#[derive(Clone, Debug)]
pub struct RichPanelNode {
    pub title: String,
    pub border_style: Style,
    pub lines: Vec<Line<'static>>,
    /// When `Some(offset)`, scrolls relative to the bottom (`0` = tail).
    /// When `None`, renders top-aligned starting at line `0`.
    pub scroll_from_bottom: Option<u16>,
    /// Render a vertical scrollbar thumb/track when `lines.len()` exceeds inner height.
    pub show_scrollbar: bool,
}

/// One slash-command entry inside a floating [`SlashPopupNode`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashPopupItem {
    pub name: String,
    pub description: String,
}

/// Floating autocomplete popup anchored directly above an [`EditorBoxNode`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashPopupNode {
    pub items: Vec<SlashPopupItem>,
    pub selected: usize,
    pub max_visible: usize,
}

/// Multi-line prompt input box with inline key-hint header, cursor, selection, and slash popup.
#[derive(Clone, Debug)]
pub struct EditorBoxNode {
    pub title: String,
    pub border_style: Style,
    pub help_text: String,
    pub prompt_prefix: String,
    pub placeholder: String,
    pub text: String,
    /// Byte index of the cursor within `text`.
    pub cursor_byte: usize,
    /// Optional non-empty byte range `(start, end)` selected within `text`.
    pub selection: Option<(usize, usize)>,
    pub focused: bool,
    pub slash_popup: Option<SlashPopupNode>,
}

/// Styled segment inside a [`StatusLineNode`].
#[derive(Clone, Debug)]
pub struct StatusItem {
    pub content: String,
    pub style: Style,
}

impl StatusItem {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            style: Style::default(),
        }
    }

    pub fn styled(content: impl Into<String>, style: Style) -> Self {
        Self {
            content: content.into(),
            style,
        }
    }
}

/// Single-row status bar with left, center, and right groups (left-priority truncation).
#[derive(Clone, Debug)]
pub struct StatusLineNode {
    pub left: Vec<StatusItem>,
    pub center: Vec<StatusItem>,
    pub right: Vec<StatusItem>,
    pub base_style: Style,
    pub separator: String,
}
