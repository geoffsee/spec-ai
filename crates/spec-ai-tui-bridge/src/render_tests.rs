use crate::ansi::ansi_to_line;
use crate::bridge::{DioxusTuiBridge, emit_view, use_bridge_state, use_viewport};
use crate::render::render_view;
use crate::view::*;
use dioxus_core::{Element, NoOpMutations, ScopeId, VNode, VirtualDom};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Constraint;
use ratatui::style::{Color, Modifier, Style};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

type ViewOut = Rc<RefCell<ViewNode>>;

fn counting_component() -> Element {
    let counter = dioxus_core::consume_context::<Rc<Cell<u32>>>();
    let view_out = dioxus_core::consume_context::<ViewOut>();

    let n = counter.get() + 1;
    counter.set(n);

    *view_out.borrow_mut() = ViewNode::Text(TextNode {
        title: format!(" Render #{n} "),
        lines: vec![format!("count={n}").into()],
        scroll: 0,
    });

    Ok(VNode::placeholder())
}

#[test]
fn dioxus_mark_dirty_does_not_rerun_component() {
    let counter = Rc::new(Cell::new(0u32));
    let view_out: ViewOut = Rc::new(RefCell::new(ViewNode::Empty));

    let mut vdom = VirtualDom::new(counting_component)
        .with_root_context(counter.clone())
        .with_root_context(view_out.clone());

    vdom.rebuild_in_place();
    assert_eq!(counter.get(), 1, "component should run once on rebuild");

    // mark_dirty + render_immediate does NOT re-run in dioxus 0.7
    vdom.mark_dirty(ScopeId::ROOT);
    vdom.render_immediate(&mut NoOpMutations);
    assert_eq!(
        counter.get(),
        1,
        "mark_dirty+render_immediate does not re-run component in 0.7"
    );
}

#[test]
fn dioxus_rebuild_in_place_reruns_component() {
    let counter = Rc::new(Cell::new(0u32));
    let view_out: ViewOut = Rc::new(RefCell::new(ViewNode::Empty));

    let mut vdom = VirtualDom::new(counting_component)
        .with_root_context(counter.clone())
        .with_root_context(view_out.clone());

    vdom.rebuild_in_place();
    assert_eq!(counter.get(), 1);

    vdom.rebuild_in_place();
    assert_eq!(counter.get(), 2, "rebuild_in_place should re-run component");

    vdom.rebuild_in_place();
    assert_eq!(counter.get(), 3);

    let view = view_out.borrow();
    match &*view {
        ViewNode::Text(t) => {
            assert!(t.title.contains("3"), "title should reflect render #3");
        },
        _ => panic!("expected Text node"),
    }
}

fn test_terminal(w: u16, h: u16) -> Terminal<TestBackend> {
    Terminal::new(TestBackend::new(w, h)).unwrap()
}

#[test]
fn empty_node_renders_without_panic() {
    let mut term = test_terminal(40, 10);
    term.draw(|f| render_view(f, f.area(), &ViewNode::Empty))
        .unwrap();
}

#[test]
fn text_node_renders_title_and_content() {
    let mut term = test_terminal(40, 10);
    let node = ViewNode::Text(TextNode {
        title: " Title ".into(),
        lines: vec!["hello world".into()],
        scroll: 0,
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
    let buf = term.backend().buffer().clone();
    let text: String = buf.content.iter().map(|c| c.symbol()).collect();
    assert!(text.contains("Title"), "buffer should contain the title");
    assert!(
        text.contains("hello world"),
        "buffer should contain the content"
    );
}

#[test]
fn styled_list_renders_items() {
    let mut term = test_terminal(40, 10);
    let node = ViewNode::StyledList(StyledListNode {
        title: " List ".into(),
        items: vec![
            ("● Alpha".into(), Color::Green),
            ("● Bravo".into(), Color::Red),
        ],
        selected: 0,
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
    let buf = term.backend().buffer().clone();
    let text: String = buf.content.iter().map(|c| c.symbol()).collect();
    assert!(text.contains("Alpha"));
    assert!(text.contains("Bravo"));
}

#[test]
fn styled_list_selected_index_respected() {
    let mut term = test_terminal(40, 10);
    let node = ViewNode::StyledList(StyledListNode {
        title: " List ".into(),
        items: vec![
            ("A".into(), Color::White),
            ("B".into(), Color::White),
            ("C".into(), Color::White),
        ],
        selected: 2,
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
}

#[test]
fn input_bar_renders_text_and_title() {
    let mut term = test_terminal(60, 5);
    let node = ViewNode::InputBar(InputBarNode {
        title: " Input ".into(),
        text: "typed text".into(),
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
    let buf = term.backend().buffer().clone();
    let text: String = buf.content.iter().map(|c| c.symbol()).collect();
    assert!(text.contains("Input"));
    assert!(text.contains("typed text"));
}

#[test]
fn row_splits_horizontally() {
    let mut term = test_terminal(80, 10);
    let node = ViewNode::Row(RowNode {
        children: vec![
            ViewNode::Text(TextNode {
                title: " Left ".into(),
                lines: vec!["L".into()],
                scroll: 0,
            }),
            ViewNode::Text(TextNode {
                title: " Right ".into(),
                lines: vec!["R".into()],
                scroll: 0,
            }),
        ],
        constraints: vec![Constraint::Percentage(50), Constraint::Percentage(50)],
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
    let buf = term.backend().buffer().clone();
    let text: String = buf.content.iter().map(|c| c.symbol()).collect();
    assert!(text.contains("Left"));
    assert!(text.contains("Right"));
}

#[test]
fn column_splits_vertically() {
    let mut term = test_terminal(40, 20);
    let node = ViewNode::Column(ColumnNode {
        children: vec![
            ViewNode::Text(TextNode {
                title: " Top ".into(),
                lines: vec!["T".into()],
                scroll: 0,
            }),
            ViewNode::Text(TextNode {
                title: " Bottom ".into(),
                lines: vec!["B".into()],
                scroll: 0,
            }),
        ],
        constraints: vec![Constraint::Percentage(50), Constraint::Percentage(50)],
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
    let buf = term.backend().buffer().clone();
    let text: String = buf.content.iter().map(|c| c.symbol()).collect();
    assert!(text.contains("Top"));
    assert!(text.contains("Bottom"));
}

#[test]
fn nested_layout() {
    let mut term = test_terminal(80, 20);
    let node = ViewNode::Column(ColumnNode {
        children: vec![
            ViewNode::Row(RowNode {
                children: vec![
                    ViewNode::StyledList(StyledListNode {
                        title: " Services ".into(),
                        items: vec![("● svc1".into(), Color::Green)],
                        selected: 0,
                    }),
                    ViewNode::Text(TextNode {
                        title: " Logs ".into(),
                        lines: vec!["log line 1".into()],
                        scroll: 0,
                    }),
                ],
                constraints: vec![Constraint::Percentage(30), Constraint::Percentage(70)],
            }),
            ViewNode::InputBar(InputBarNode {
                title: " Input ".into(),
                text: "hi".into(),
            }),
        ],
        constraints: vec![Constraint::Min(1), Constraint::Length(3)],
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
    let buf = term.backend().buffer().clone();
    let text: String = buf.content.iter().map(|c| c.symbol()).collect();
    assert!(text.contains("Services"));
    assert!(text.contains("Logs"));
    assert!(text.contains("Input"));
}

#[test]
fn text_scroll_offset_zero_shows_tail() {
    let mut term = test_terminal(40, 6);
    let lines: Vec<ratatui::text::Line<'static>> =
        (0..20).map(|i| format!("line {i}").into()).collect();
    let node = ViewNode::Text(TextNode {
        title: " Log ".into(),
        lines,
        scroll: 0,
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
    let buf = term.backend().buffer().clone();
    let text: String = buf.content.iter().map(|c| c.symbol()).collect();
    assert!(text.contains("line 19") || text.contains("line 18"));
}

#[test]
fn text_scroll_offset_nonzero_shows_earlier_lines() {
    let mut term = test_terminal(40, 6);
    let lines: Vec<ratatui::text::Line<'static>> =
        (0..20).map(|i| format!("line {i}").into()).collect();
    let node = ViewNode::Text(TextNode {
        title: " Log ".into(),
        lines,
        scroll: 10,
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
    let buf = term.backend().buffer().clone();
    let text: String = buf.content.iter().map(|c| c.symbol()).collect();
    assert!(!text.contains("line 19"));
}

#[test]
fn zero_size_terminal_does_not_panic() {
    let mut term = test_terminal(0, 0);
    let node = ViewNode::Row(RowNode {
        children: vec![ViewNode::Empty],
        constraints: vec![Constraint::Min(1)],
    });
    let _ = term.draw(|f| render_view(f, f.area(), &node));
}

#[test]
fn more_children_than_constraints() {
    let mut term = test_terminal(40, 10);
    let node = ViewNode::Row(RowNode {
        children: vec![
            ViewNode::Text(TextNode {
                title: "A".into(),
                lines: vec![],
                scroll: 0,
            }),
            ViewNode::Text(TextNode {
                title: "B".into(),
                lines: vec![],
                scroll: 0,
            }),
            ViewNode::Text(TextNode {
                title: "C".into(),
                lines: vec![],
                scroll: 0,
            }),
        ],
        constraints: vec![Constraint::Percentage(50), Constraint::Percentage(50)],
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
}

#[test]
fn update_notice_renders_above_help_in_a_small_terminal() {
    let mut terminal = Terminal::new(TestBackend::new(45, 5)).unwrap();
    let node = ViewNode::Column(ColumnNode {
        children: vec![
            ViewNode::Text(TextNode {
                title: "Logs".into(),
                lines: vec!["ready".into()],
                scroll: 0,
            }),
            ViewNode::Notice("Muxox 2.0.0 available: muxox update".into()),
            ViewNode::HelpBar(HelpBarNode {
                bindings: vec![("q".into(), "Quit".into())],
            }),
        ],
        constraints: vec![
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ],
    });
    terminal.draw(|f| render_view(f, f.area(), &node)).unwrap();
    let buffer = terminal.backend().buffer();
    let row = |y| (0..45).map(|x| buffer[(x, y)].symbol()).collect::<String>();
    assert!(row(1).contains("ready"));
    assert!(row(3).contains("muxox update"));
    assert!(row(4).contains("Quit"));
}

#[test]
fn rich_panel_scrolls_from_bottom_and_renders_scrollbar() {
    let mut term = test_terminal(30, 6);
    let lines: Vec<ratatui::text::Line<'static>> =
        (0..15).map(|i| format!("msg-{i}").into()).collect();
    let node = ViewNode::RichPanel(RichPanelNode {
        title: "Conversation".into(),
        border_style: Style::default().fg(Color::Cyan),
        lines,
        scroll_from_bottom: Some(0),
        show_scrollbar: true,
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
    let buf = term.backend().buffer();
    let all: String = buf.content.iter().map(|c| c.symbol()).collect();
    assert!(all.contains("msg-14"));
    assert!(all.contains('█') || all.contains('░'));
}

#[test]
fn editor_box_renders_slash_popup_above_input() {
    let mut term = test_terminal(70, 14);
    let node = ViewNode::Column(ColumnNode {
        children: vec![
            ViewNode::RichPanel(RichPanelNode {
                title: "Conversation".into(),
                border_style: Style::default(),
                lines: vec!["chat history".into()],
                scroll_from_bottom: Some(0),
                show_scrollbar: false,
            }),
            ViewNode::EditorBox(EditorBoxNode {
                title: "Input".into(),
                border_style: Style::default().fg(Color::Cyan),
                help_text: "↑/↓: select | Enter: run".into(),
                prompt_prefix: "▸ ".into(),
                placeholder: "Ask spec-ai...".into(),
                text: "/mo".into(),
                cursor_byte: 3,
                selection: None,
                focused: true,
                slash_popup: Some(SlashPopupNode {
                    items: vec![SlashPopupItem {
                        name: "model".into(),
                        description: "Show or switch model".into(),
                    }],
                    selected: 0,
                    max_visible: 6,
                }),
            }),
        ],
        constraints: vec![Constraint::Min(1), Constraint::Length(6)],
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
    let all: String = term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(all.contains("/model"));
    assert!(all.contains("Show or switch model"));
    assert!(all.contains("/mo"));
}

#[test]
fn status_line_preserves_left_priority_when_narrow() {
    let mut term = test_terminal(32, 1);
    let node = ViewNode::StatusLine(StatusLineNode {
        left: vec![StatusItem::styled(
            "Approve shell? y/n",
            Style::default().fg(Color::Yellow),
        )],
        center: vec![StatusItem::new("Working")],
        right: vec![
            StatusItem::new("Model: openai/gpt-5"),
            StatusItem::new("Ctrl+C: quit"),
        ],
        base_style: Style::default().bg(Color::DarkGray).fg(Color::White),
        separator: " │ ".into(),
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
    let row: String = (0..32)
        .map(|x| term.backend().buffer()[(x, 0)].symbol())
        .collect();
    assert!(row.contains("Approve shell? y/n"), "{row}");
}

#[test]
fn dioxus_tui_bridge_drives_state_and_viewport_into_ratatui() {
    fn demo_root() -> Element {
        let state = use_bridge_state::<u32>();
        let viewport = use_viewport();
        let val = *state.borrow();
        emit_view(ViewNode::Text(TextNode {
            title: format!(" {}x{} ", viewport.width, viewport.height),
            lines: vec![format!("value={val}").into()],
            scroll: 0,
        }))
    }

    let mut bridge = DioxusTuiBridge::new(7u32, demo_root);
    let mut term = test_terminal(50, 8);
    bridge.draw(&mut term).unwrap();
    let text1: String = term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text1.contains("50x8"));
    assert!(text1.contains("value=7"));

    *bridge.state_mut() = 42;
    bridge.draw(&mut term).unwrap();
    let text2: String = term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text2.contains("value=42"));
}

#[test]
fn ansi_to_line_parses_bold_and_fg_colors() {
    let line = ansi_to_line("\x1b[1;32mOK\x1b[0m plain");
    assert_eq!(line.spans.len(), 2);
    assert_eq!(line.spans[0].content, "OK");
    assert_eq!(line.spans[0].style.fg, Some(Color::Green));
    assert!(line.spans[0].style.add_modifier.contains(Modifier::BOLD));
    assert_eq!(line.spans[1].content, " plain");
}

#[test]
fn ansi_to_line_discards_dangling_csi_without_duplicating_prefix() {
    let line = ansi_to_line("abc\x1b[3");
    assert_eq!(line.spans.len(), 1);
    assert_eq!(line.spans[0].content, "abc");
}

#[test]
fn dioxus_mark_dirty_app_scope_reruns_component_without_remounting() {
    let counter = Rc::new(Cell::new(0u32));
    let view_out: ViewOut = Rc::new(RefCell::new(ViewNode::Empty));

    let mut vdom = VirtualDom::new(counting_component)
        .with_root_context(counter.clone())
        .with_root_context(view_out.clone());

    vdom.rebuild_in_place();
    assert_eq!(counter.get(), 1);

    vdom.mark_dirty(ScopeId::APP);
    vdom.render_immediate(&mut NoOpMutations);
    assert_eq!(counter.get(), 2);

    vdom.mark_dirty(ScopeId::APP);
    vdom.render_immediate(&mut NoOpMutations);
    assert_eq!(counter.get(), 3);
}

#[test]
fn editor_and_status_line_sanitize_control_characters() {
    let mut term = test_terminal(50, 8);
    let node = ViewNode::Column(ColumnNode {
        children: vec![
            ViewNode::EditorBox(EditorBoxNode {
                title: "Input".into(),
                border_style: Style::default(),
                help_text: "help".into(),
                prompt_prefix: "▸ ".into(),
                placeholder: "".into(),
                text: "a\tb\rc\x1bd".into(),
                cursor_byte: 7,
                selection: None,
                focused: true,
                slash_popup: None,
            }),
            ViewNode::StatusLine(StatusLineNode {
                left: vec![StatusItem::new("err:\x1b[31mboom\r\t")],
                center: vec![],
                right: vec![],
                base_style: Style::default(),
                separator: " | ".into(),
            }),
        ],
        constraints: vec![Constraint::Length(6), Constraint::Length(1)],
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
    for cell in &term.backend().buffer().content {
        assert!(
            !cell.symbol().chars().any(char::is_control),
            "control character leaked into terminal cell: {:?}",
            cell.symbol()
        );
    }
}

#[test]
fn slash_popup_scroll_keeps_selected_item_visible_on_short_frame() {
    let mut term = test_terminal(60, 5);
    let items: Vec<SlashPopupItem> = (0..8)
        .map(|i| SlashPopupItem {
            name: format!("cmd{i}"),
            description: format!("desc {i}"),
        })
        .collect();
    let node = ViewNode::Column(ColumnNode {
        children: vec![ViewNode::EditorBox(EditorBoxNode {
            title: "Input".into(),
            border_style: Style::default(),
            help_text: "".into(),
            prompt_prefix: "▸ ".into(),
            placeholder: "".into(),
            text: "/cmd".into(),
            cursor_byte: 4,
            selection: None,
            focused: true,
            slash_popup: Some(SlashPopupNode {
                items,
                selected: 5,
                max_visible: 6,
            }),
        })],
        constraints: vec![Constraint::Length(5)],
    });
    term.draw(|f| render_view(f, f.area(), &node)).unwrap();
    let all: String = term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        all.contains("/cmd5"),
        "selected item /cmd5 not visible: {all}"
    );
}
