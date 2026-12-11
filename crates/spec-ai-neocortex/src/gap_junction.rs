//! Gap Junction Model for Electrical Coupling
//!
//! Implements the GapJunctionModel from neocortex.ts for interneuron
//! electrical coupling (primarily between inhibitory neurons).

use crate::config::BiophysicalConfig;
use crate::kernel::gap_junction_current;
use serde::{Deserialize, Serialize};

/// Gap junction state
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GapJunctionState {
    /// Conductance (nS)
    pub g_ns: f32,

    /// Whether the junction is active
    pub active: bool,
}

impl Default for GapJunctionState {
    fn default() -> Self {
        Self {
            g_ns: 0.05,
            active: true,
        }
    }
}

/// Gap junction parameters
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GapJunctionParams {
    /// Pre-synaptic neuron index
    pub pre_index: usize,

    /// Post-synaptic neuron index
    pub post_index: usize,

    /// Base conductance (nS)
    pub base_g_ns: f32,
}

impl GapJunctionParams {
    pub fn new(pre_index: usize, post_index: usize, base_g_ns: f32) -> Self {
        Self {
            pre_index,
            post_index,
            base_g_ns,
        }
    }
}

/// Complete gap junction
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GapJunction {
    pub params: GapJunctionParams,
    pub state: GapJunctionState,
}

impl GapJunction {
    pub fn new(params: GapJunctionParams) -> Self {
        let mut state = GapJunctionState::default();
        state.g_ns = params.base_g_ns;
        Self { params, state }
    }

    /// Compute current from pre to post
    ///
    /// I = g * (V_post - V_pre)
    /// Positive current means flow from pre to post (depolarizing post)
    pub fn current(&self, v_pre: f32, v_post: f32) -> f32 {
        if !self.state.active {
            return 0.0;
        }
        gap_junction_current(v_pre, v_post, self.state.g_ns)
    }

    /// Apply coupling to both neurons (current conservation)
    ///
    /// Returns (I_pre, I_post) where I_pre = -I_post
    pub fn couple(&self, v_pre: f32, v_post: f32) -> (f32, f32) {
        let i = self.current(v_pre, v_post);
        (-i, i) // Pre loses current, post gains
    }

    /// Set conductance
    pub fn set_conductance(&mut self, g_ns: f32) {
        self.state.g_ns = g_ns.max(0.0);
    }

    /// Enable/disable
    pub fn set_active(&mut self, active: bool) {
        self.state.active = active;
    }
}

/// Gap junction builder for column construction
pub struct GapJunctionBuilder {
    base_g_ns: f32,
}

impl GapJunctionBuilder {
    pub fn new(base_g_ns: f32) -> Self {
        Self { base_g_ns }
    }

    /// Create gap junction between two inhibitory neurons
    pub fn inhibitory_inhibitory(&self, pre_index: usize, post_index: usize) -> GapJunction {
        GapJunction::new(GapJunctionParams::new(
            pre_index,
            post_index,
            self.base_g_ns,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gap_junction_creation() {
        let builder = GapJunctionBuilder::new(0.05);
        let gj = builder.inhibitory_inhibitory(0, 1);
        assert_eq!(gj.params.pre_index, 0);
        assert_eq!(gj.params.post_index, 1);
        assert_eq!(gj.state.g_ns, 0.05);
        assert!(gj.state.active);
    }

    #[test]
    fn test_current_direction() {
        let builder = GapJunctionBuilder::new(0.1);
        let gj = builder.inhibitory_inhibitory(0, 1);

        // Pre at -70, Post at -60 -> current flows pre->post (depolarizing post)
        let i = gj.current(-70.0, -60.0);
        assert!(i > 0.0);

        // Pre at -60, Post at -70 -> current flows post->pre
        let i = gj.current(-60.0, -70.0);
        assert!(i < 0.0);
    }

    #[test]
    fn test_couple_conservation() {
        let builder = GapJunctionBuilder::new(0.1);
        let gj = builder.inhibitory_inhibitory(0, 1);

        let (i_pre, i_post) = gj.couple(-70.0, -60.0);
        assert!((i_pre + i_post).abs() < 1e-6); // Current conservation
        assert!(i_pre < 0.0); // Pre loses current
        assert!(i_post > 0.0); // Post gains current
    }

    #[test]
    fn test_inactive_junction() {
        let builder = GapJunctionBuilder::new(0.1);
        let mut gj = builder.inhibitory_inhibitory(0, 1);
        gj.set_active(false);

        let i = gj.current(-70.0, -60.0);
        assert_eq!(i, 0.0);
    }
}
