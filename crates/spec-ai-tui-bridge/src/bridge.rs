//! Layer 1 -> Layer 2 -> Layer 3 driver: headless Dioxus `VirtualDom` bridge.
//!
//! Adapted from `geoffsee/muxox` (`crates/muxox/src/modes/tui.rs` and `crates/tui-bridge`).

use std::cell::{Cell, Ref, RefCell, RefMut};
use std::rc::Rc;

use dioxus_core::{Element, NoOpMutations, ScopeId, VNode, VirtualDom};
use ratatui::Terminal;
use ratatui::backend::Backend;

use crate::render::render_view;
use crate::view::ViewNode;

/// Current terminal viewport `(width, height)` exposed to Dioxus root components via context.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewportSize {
    pub width: u16,
    pub height: u16,
}

type ViewOut = Rc<RefCell<ViewNode>>;
type ViewportCtx = Rc<Cell<ViewportSize>>;

/// Consume the shared application state `Rc<RefCell<S>>` inside a Dioxus bridge component.
pub fn use_bridge_state<S: 'static>() -> Rc<RefCell<S>> {
    dioxus_core::consume_context::<Rc<RefCell<S>>>()
}

/// Read the active terminal [`ViewportSize`] inside a Dioxus bridge component.
pub fn use_viewport() -> ViewportSize {
    dioxus_core::consume_context::<ViewportCtx>().get()
}

/// Emit the computed [`ViewNode`] tree from a Dioxus bridge component and return a placeholder `VNode`.
pub fn emit_view(node: ViewNode) -> Element {
    let view_out = dioxus_core::consume_context::<ViewOut>();
    *view_out.borrow_mut() = node;
    Ok(VNode::placeholder())
}

/// Headless Dioxus `VirtualDom` wrapper that drives `S -> ViewNode -> ratatui::Frame`.
pub struct DioxusTuiBridge<S: 'static> {
    state: Rc<RefCell<S>>,
    viewport: ViewportCtx,
    view_out: ViewOut,
    vdom: VirtualDom,
}

impl<S: 'static> DioxusTuiBridge<S> {
    /// Initialize a headless Dioxus `VirtualDom` with root contexts for `S`, [`ViewportSize`], and [`ViewNode`].
    pub fn new(initial_state: S, root_component: fn() -> Element) -> Self {
        let state = Rc::new(RefCell::new(initial_state));
        let viewport = Rc::new(Cell::new(ViewportSize {
            width: 80,
            height: 24,
        }));
        let view_out = Rc::new(RefCell::new(ViewNode::Empty));

        let mut vdom = VirtualDom::new(root_component)
            .with_root_context(state.clone())
            .with_root_context(viewport.clone())
            .with_root_context(view_out.clone());
        vdom.rebuild_in_place();

        Self {
            state,
            viewport,
            view_out,
            vdom,
        }
    }

    /// Borrow application state immutably.
    pub fn state(&self) -> Ref<'_, S> {
        self.state.borrow()
    }

    /// Borrow application state mutably.
    pub fn state_mut(&self) -> RefMut<'_, S> {
        self.state.borrow_mut()
    }

    /// Re-run the mounted Dioxus root component (`ScopeId::APP`) for `(width, height)`
    /// without remounting the root scope, and clone the resulting [`ViewNode`].
    pub fn rebuild_view(&mut self, width: u16, height: u16) -> ViewNode {
        self.viewport.set(ViewportSize { width, height });
        self.vdom.mark_dirty(ScopeId::APP);
        self.vdom.render_immediate(&mut NoOpMutations);
        self.view_out.borrow().clone()
    }

    /// Re-run the mounted Dioxus root component (`ScopeId::APP`) for the terminal's
    /// current size and paint onto Ratatui.
    pub fn draw<B: Backend>(&mut self, terminal: &mut Terminal<B>) -> Result<(), B::Error> {
        let size = terminal.size()?;
        self.viewport.set(ViewportSize {
            width: size.width,
            height: size.height,
        });
        self.vdom.mark_dirty(ScopeId::APP);
        self.vdom.render_immediate(&mut NoOpMutations);
        let view = self.view_out.borrow();
        terminal.draw(|frame| render_view(frame, frame.area(), &view))?;
        Ok(())
    }
}
