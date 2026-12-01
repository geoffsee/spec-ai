//! Discrete Sequence Memory (SDR + Temporal Memory + Anomaly Detection)
//!
//! Ported from neocortex.ts with biological constraints and telemetry.

use crate::{BiophysicalConfig, DiscreteMemoryConfig};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

/// Sparse Distributed Representation (SDR)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SDR {
    /// Sorted indices of active bits
    pub active_bits: Vec<usize>,
    /// Total dimensions
    pub dimensions: usize,
}

impl SDR {
    /// Create new SDR from active bit indices
    pub fn new(active_bits: Vec<usize>, dimensions: usize) -> Self {
        let mut bits = active_bits;
        bits.sort();
        bits.dedup();
        // Filter out of bounds
        bits.retain(|&i| i < dimensions);
        Self {
            active_bits: bits,
            dimensions,
        }
    }

    /// Create empty SDR
    pub fn empty(dimensions: usize) -> Self {
        Self {
            active_bits: Vec::new(),
            dimensions,
        }
    }

    /// Get density (number of active bits)
    pub fn density(&self) -> usize {
        self.active_bits.len()
    }

    /// Check if bit is active
    pub fn is_active(&self, bit: usize) -> bool {
        self.active_bits.binary_search(&bit).is_ok()
    }

    /// Compute overlap with another SDR
    pub fn overlap(&self, other: &SDR) -> usize {
        let mut count = 0;
        let mut i = 0;
        let mut j = 0;
        while i < self.active_bits.len() && j < other.active_bits.len() {
            match self.active_bits[i].cmp(&other.active_bits[j]) {
                std::cmp::Ordering::Equal => {
                    count += 1;
                    i += 1;
                    j += 1;
                }
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
            }
        }
        count
    }

    /// Compute Jaccard similarity
    pub fn jaccard(&self, other: &SDR) -> f32 {
        let inter = self.overlap(other) as f32;
        let union = self.density() as f32 + other.density() as f32 - inter;
        if union == 0.0 { 1.0 } else { inter / union }
    }

    /// Compute Jaccard distance (1 - similarity)
    pub fn jaccard_distance(&self, other: &SDR) -> f32 {
        1.0 - self.jaccard(other)
    }

    /// Union with another SDR
    pub fn union(&self, other: &SDR) -> SDR {
        let mut result = self.active_bits.clone();
        result.extend(other.active_bits.iter());
        result.sort();
        result.dedup();
        SDR {
            active_bits: result,
            dimensions: self.dimensions,
        }
    }

    /// Intersection with another SDR
    pub fn intersection(&self, other: &SDR) -> SDR {
        let mut result = Vec::new();
        let mut i = 0;
        let mut j = 0;
        while i < self.active_bits.len() && j < other.active_bits.len() {
            match self.active_bits[i].cmp(&other.active_bits[j]) {
                std::cmp::Ordering::Equal => {
                    result.push(self.active_bits[i]);
                    i += 1;
                    j += 1;
                }
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
            }
        }
        SDR {
            active_bits: result,
            dimensions: self.dimensions,
        }
    }
}

/// Distal segment on a cell
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DistalSegment {
    /// Target cell index
    pub target_cell: usize,
    /// Synapses: (source_cell, permanence)
    pub synapses: Vec<(usize, f32)>,
    /// Segment ID
    pub id: usize,
}

impl DistalSegment {
    pub fn new(target_cell: usize, id: usize) -> Self {
        Self {
            target_cell,
            synapses: Vec::new(),
            id,
        }
    }

    /// Get active synapses (permanence >= connected_permanence)
    pub fn active_synapses(&self, connected_permanence: f32) -> Vec<usize> {
        self.synapses
            .iter()
            .filter(|(_, perm)| *perm >= connected_permanence)
            .map(|(src, _)| *src)
            .collect()
    }

    /// Compute overlap with active cells
    pub fn overlap(&self, active_cells: &[usize], connected_permanence: f32) -> usize {
        let active_syns = self.active_synapses(connected_permanence);
        let mut count = 0;
        let mut i = 0;
        let mut j = 0;
        let mut active_sorted = active_syns;
        active_sorted.sort();
        while i < active_sorted.len() && j < active_cells.len() {
            match active_sorted[i].cmp(&active_cells[j]) {
                std::cmp::Ordering::Equal => {
                    count += 1;
                    i += 1;
                    j += 1;
                }
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
            }
        }
        count
    }

    /// Reinforce synapses from active cells
    pub fn reinforce(
        &mut self,
        active_cells: &[usize],
        permanence_inc: f32,
        connected_permanence: f32,
        max_synapses: usize,
    ) {
        let active_set: HashSet<usize> = active_cells.iter().cloned().collect();

        // Reinforce existing synapses from active cells
        for (src, perm) in &mut self.synapses {
            if active_set.contains(src) {
                *perm = (*perm + permanence_inc).min(1.0);
            } else {
                *perm = (*perm - permanence_inc).max(0.0);
            }
        }

        // Add new synapses from active cells not yet connected
        let mut new_synapses: Vec<(usize, f32)> = active_cells
            .iter()
            .filter(|src| !self.synapses.iter().any(|(s, _)| s == *src))
            .map(|src| (*src, self.initial_permanence()))
            .collect();

        // Sort by some heuristic and take up to max_synapses
        // For simplicity, just append
        self.synapses.append(&mut new_synapses);

        // Prune if over limit
        if self.synapses.len() > max_synapses {
            self.synapses.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            self.synapses.truncate(max_synapses);
        }
    }

    fn initial_permanence(&self) -> f32 {
        0.21 // default
    }
}

/// Mini-column with cells and distal segments
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MiniColumn {
    /// Column index
    pub index: usize,
    /// Cell states: (is_active, was_active, is_predicted)
    pub cells: Vec<CellState>,
    /// Distal segments on cells in this column
    pub segments: Vec<DistalSegment>,
    /// Next segment ID
    next_segment_id: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CellState {
    pub is_active: bool,
    pub was_active: bool,
    pub is_predicted: bool,
}

impl MiniColumn {
    pub fn new(index: usize, cells_per_column: usize) -> Self {
        Self {
            index,
            cells: vec![
                CellState {
                    is_active: false,
                    was_active: false,
                    is_predicted: false
                };
                cells_per_column
            ],
            segments: Vec::new(),
            next_segment_id: 0,
        }
    }

    /// Get active cell indices (global cell indices)
    pub fn active_cells(&self, col_offset: usize) -> Vec<usize> {
        self.cells
            .iter()
            .enumerate()
            .filter(|(_, c)| c.is_active)
            .map(|(i, _)| col_offset + i)
            .collect()
    }

    /// Get predicted cell indices
    pub fn predicted_cells(&self, col_offset: usize) -> Vec<usize> {
        self.cells
            .iter()
            .enumerate()
            .filter(|(_, c)| c.is_predicted)
            .map(|(i, _)| col_offset + i)
            .collect()
    }

    /// Get winner cells (active AND predicted)
    pub fn winner_cells(&self, col_offset: usize) -> Vec<usize> {
        self.cells
            .iter()
            .enumerate()
            .filter(|(_, c)| c.is_active && c.is_predicted)
            .map(|(i, _)| col_offset + i)
            .collect()
    }

    /// Add new segment to a cell
    pub fn add_segment(&mut self, cell_idx: usize, connected_permanence: f32) -> usize {
        let seg_id = self.next_segment_id;
        self.next_segment_id += 1;
        let global_cell = self.index * self.cells.len() + cell_idx;
        let segment = DistalSegment::new(global_cell, seg_id);
        self.segments.push(segment);
        seg_id
    }
}

/// Output from a discrete tick
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscreteOutput {
    /// Active columns after inhibition
    pub active_columns: SDR,
    /// Predicted columns (union of all predicted cells' columns)
    pub predictive_columns: SDR,
    /// Anomaly score (Jaccard distance between active and predicted)
    pub anomaly_score: f32,
    /// True if anomaly > threshold
    pub is_anomaly: bool,
    /// Predicted label (if decoder attached)
    pub predicted_label: Option<usize>,
}

impl Default for DiscreteOutput {
    fn default() -> Self {
        Self {
            active_columns: SDR::empty(2048),
            predictive_columns: SDR::empty(2048),
            anomaly_score: 0.0,
            is_anomaly: false,
            predicted_label: None,
        }
    }
}

/// Predictive context for coupling
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PredictiveContext {
    /// Active columns SDR
    pub active_columns: SDR,
    /// Predictive columns SDR
    pub predictive_columns: SDR,
    /// Confidence (overlap / active)
    pub confidence: f32,
    /// Anomaly score
    pub anomaly_score: f32,
    /// Predicted label
    pub predicted_label: i64,
    /// Predicted confidence
    pub predicted_confidence: f32,
}

/// Discrete Sequence Memory main struct
#[derive(Debug)]
pub struct DiscreteSequenceMemory {
    config: DiscreteMemoryConfig,
    columns: Vec<MiniColumn>,
    /// Previously active columns (for learning)
    prev_active_columns: SDR,
    /// Previously active cells (for learning)
    prev_active_cells: Vec<usize>,
    /// Previously predicted cells
    prev_predicted_cells: Vec<usize>,
    /// Columns containing the currently predicted cells
    prev_predicted_columns: SDR,
    /// Anomaly score history
    anomaly_history: VecDeque<f32>,
    /// Step counter
    step: u64,
    /// RNG
    rng: fastrand::Rng,
    /// Segment ID counter
    segment_counter: usize,
}

impl DiscreteSequenceMemory {
    /// Create new discrete sequence memory
    pub fn new(config: DiscreteMemoryConfig, seed: u64) -> Result<Self> {
        config.validate()?;
        let rng = fastrand::Rng::with_seed(seed);

        let sdr_dimensions = config.sdr_dimensions;
        let num_columns = config.num_columns;
        let cells_per_column = config.cells_per_column;

        let mut columns = Vec::with_capacity(num_columns);
        for i in 0..num_columns {
            columns.push(MiniColumn::new(i, cells_per_column));
        }

        Ok(Self {
            config,
            columns,
            prev_active_columns: SDR::empty(sdr_dimensions),
            prev_active_cells: Vec::new(),
            prev_predicted_cells: Vec::new(),
            prev_predicted_columns: SDR::empty(sdr_dimensions),
            anomaly_history: VecDeque::with_capacity(1000),
            step: 0,
            rng,
            segment_counter: 0,
        })
    }

    /// Process one discrete tick
    pub fn tick(&mut self, input: &SDR) -> DiscreteOutput {
        self.step += 1;
        let cells_per_column = self.config.cells_per_column;
        let dimensions = self.config.sdr_dimensions;

        // 1. Proximal input: each column owns a contiguous block of input
        //    bits, so the active columns are a real function of the input SDR.
        let active_column_indices = self.active_columns_for(input);

        // 2. Pick the cell that represents each active column. The choice is
        //    a function of the previous active columns, so the same sequence
        //    context always maps to the same cells and can be predicted.
        let mut active_cells = Vec::with_capacity(active_column_indices.len());
        let mut predicted_active_columns = 0usize;
        for &col_idx in &active_column_indices {
            let cell_idx = self.context_cell(col_idx);
            let global_cell = col_idx * cells_per_column + cell_idx;
            let col = &mut self.columns[col_idx];
            if col.cells[cell_idx].is_predicted {
                predicted_active_columns += 1;
            }
            for cell in &mut col.cells {
                cell.is_active = false;
            }
            col.cells[cell_idx].is_active = true;
            col.cells[cell_idx].was_active = true;
            active_cells.push(global_cell);
        }
        active_cells.sort_unstable();

        // 3. Learning: the cells active now must become predictable from the
        //    cells that were active on the previous tick.
        let prev_active = std::mem::take(&mut self.prev_active_cells);
        if !prev_active.is_empty() {
            self.learn(&active_cells, &prev_active);
        }

        // 4. Predict the next tick from the cells active now.
        let (predicted_cells, predicted_columns) = self.compute_predictions(&active_cells);

        // 5. Anomaly: the share of active columns that were not predicted.
        let active_columns_sdr = SDR::new(active_column_indices.clone(), dimensions);
        let anomaly = if active_column_indices.is_empty() {
            0.0
        } else {
            1.0 - predicted_active_columns as f32 / active_column_indices.len() as f32
        };
        self.anomaly_history.push_back(anomaly);
        if self.anomaly_history.len() > 1000 {
            self.anomaly_history.pop_front();
        }

        let predictive_columns_sdr = SDR::new(predicted_columns, dimensions);

        // 6. Carry state to the next tick.
        self.prev_active_columns = active_columns_sdr.clone();
        self.prev_active_cells = active_cells;
        self.prev_predicted_cells = predicted_cells;
        self.prev_predicted_columns = predictive_columns_sdr.clone();

        for col in &mut self.columns {
            for cell in &mut col.cells {
                cell.was_active = false;
            }
        }

        DiscreteOutput {
            active_columns: active_columns_sdr,
            predictive_columns: predictive_columns_sdr,
            anomaly_score: anomaly,
            is_anomaly: anomaly > self.config.anomaly_threshold,
            predicted_label: None,
        }
    }

    /// Columns winning global inhibition for `input`.
    fn active_columns_for(&self, input: &SDR) -> Vec<usize> {
        let dimensions = self.config.sdr_dimensions.max(1);
        let num_columns = self.config.num_columns;
        let mut overlaps = vec![0u32; num_columns];
        for &bit in &input.active_bits {
            let col = bit * num_columns / dimensions;
            if col < num_columns {
                overlaps[col] += 1;
            }
        }
        let mut order: Vec<usize> = (0..num_columns).filter(|&c| overlaps[c] > 0).collect();
        order.sort_by(|&a, &b| overlaps[b].cmp(&overlaps[a]).then(a.cmp(&b)));
        order.truncate(self.config.global_inhibition);
        order.sort_unstable();
        order
    }

    /// Cell representing `col_idx` in the current sequence context.
    fn context_cell(&self, col_idx: usize) -> usize {
        let cells = self.config.cells_per_column.max(1);
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for &bit in &self.prev_active_columns.active_bits {
            h = (h ^ bit as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
        h = (h ^ col_idx as u64).wrapping_mul(0x0000_0100_0000_01b3);
        (h % cells as u64) as usize
    }

    /// Reinforce the segments that predicted the current cells, punish the
    /// ones that mispredicted, and grow a segment for every active cell that
    /// nothing predicted. The growth step is what lets a first exposure to a
    /// sequence become a prediction on the second.
    fn learn(&mut self, active_cells: &[usize], prev_active: &[usize]) {
        let cells_per_column = self.config.cells_per_column;
        let connected = self.config.connected_permanence;
        let min_synapses = self.config.min_synapses;
        let active_set: HashSet<usize> = active_cells.iter().copied().collect();
        let max_segments = (cells_per_column * 2).max(4);

        let mut matched: HashSet<usize> = HashSet::new();
        for col in &mut self.columns {
            for segment in &mut col.segments {
                let predicts = segment.overlap(prev_active, connected) >= min_synapses;
                if !predicts {
                    continue;
                }
                if active_set.contains(&segment.target_cell) {
                    matched.insert(segment.target_cell);
                    segment.reinforce(
                        prev_active,
                        self.config.permanence_inc,
                        connected,
                        self.config.max_synapses_per_segment,
                    );
                } else {
                    for (_, perm) in &mut segment.synapses {
                        *perm = (*perm - self.config.permanence_dec).max(0.0);
                    }
                }
            }
            col.segments
                .retain(|s| s.synapses.iter().any(|(_, p)| *p > 0.0));
        }

        let initial = (connected + self.config.permanence_inc).min(1.0);
        for &cell in active_cells {
            if matched.contains(&cell) {
                continue;
            }
            let col_idx = cell / cells_per_column;
            if col_idx >= self.columns.len() {
                continue;
            }
            let id = self.segment_counter;
            self.segment_counter += 1;
            let mut segment = DistalSegment::new(cell, id);
            segment.synapses = prev_active
                .iter()
                .take(self.config.max_synapses_per_segment)
                .map(|&src| (src, initial))
                .collect();
            let col = &mut self.columns[col_idx];
            col.segments.push(segment);
            if col.segments.len() > max_segments {
                // Drop the least established segment for this column.
                let weakest = col
                    .segments
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| {
                        let sa: f32 = a.synapses.iter().map(|(_, p)| *p).sum();
                        let sb: f32 = b.synapses.iter().map(|(_, p)| *p).sum();
                        sa.total_cmp(&sb)
                    })
                    .map(|(i, _)| i);
                if let Some(i) = weakest {
                    col.segments.remove(i);
                }
            }
        }
    }

    /// Cells and columns predicted by the segments matching `active_cells`.
    fn compute_predictions(&mut self, active_cells: &[usize]) -> (Vec<usize>, Vec<usize>) {
        let cells_per_column = self.config.cells_per_column;
        let connected = self.config.connected_permanence;
        let min_synapses = self.config.min_synapses;

        let mut predictions = Vec::new();
        for col in &self.columns {
            for segment in &col.segments {
                if segment.overlap(active_cells, connected) >= min_synapses {
                    predictions.push(segment.target_cell);
                }
            }
        }
        predictions.sort_unstable();
        predictions.dedup();

        for col in &mut self.columns {
            for cell in &mut col.cells {
                cell.is_predicted = false;
            }
        }
        let mut columns = Vec::with_capacity(predictions.len());
        for &cell in &predictions {
            let col_idx = cell / cells_per_column;
            let cell_idx = cell % cells_per_column;
            if col_idx < self.columns.len() && cell_idx < cells_per_column {
                self.columns[col_idx].cells[cell_idx].is_predicted = true;
                columns.push(col_idx);
            }
        }
        columns.sort_unstable();
        columns.dedup();
        (predictions, columns)
    }
    /// Get anomaly score
    pub fn anomaly_score(&self) -> f32 {
        self.anomaly_history.back().copied().unwrap_or(0.0)
    }

    /// Get mean anomaly over history
    pub fn mean_anomaly(&self) -> f32 {
        if self.anomaly_history.is_empty() {
            return 0.0;
        }
        self.anomaly_history.iter().sum::<f32>() / self.anomaly_history.len() as f32
    }

    /// Get current active columns
    pub fn active_columns(&self) -> &SDR {
        &self.prev_active_columns
    }

    /// Get current predictive columns
    pub fn predicted_columns(&self) -> &SDR {
        &self.prev_predicted_columns
    }

    /// Configuration in use.
    pub fn config(&self) -> &DiscreteMemoryConfig {
        &self.config
    }

    /// Get predictive context for coupling
    pub fn get_predictive_context(&self, target_neuron_count: usize) -> PredictiveContext {
        let confidence = if self.prev_active_columns.density() > 0 {
            self.prev_active_columns
                .overlap(&self.prev_predicted_columns) as f32
                / self.prev_active_columns.density() as f32
        } else {
            0.0
        };

        PredictiveContext {
            active_columns: self.prev_active_columns.clone(),
            predictive_columns: self.prev_predicted_columns.clone(),
            confidence,
            anomaly_score: self.anomaly_score(),
            predicted_label: 0,
            predicted_confidence: confidence,
        }
    }

    /// Create snapshot
    pub fn snapshot(&self) -> DiscreteMemorySnapshot {
        DiscreteMemorySnapshot {
            config: self.config.clone(),
            columns: self.columns.clone(),
            prev_active_columns: self.prev_active_columns.clone(),
            prev_active_cells: self.prev_active_cells.clone(),
            prev_predicted_cells: self.prev_predicted_cells.clone(),
            prev_predicted_columns: self.prev_predicted_columns.clone(),
            anomaly_history: self.anomaly_history.clone(),
            step: self.step,
            rng_seed: self.rng.get_seed(),
            segment_counter: self.segment_counter,
        }
    }

    /// Restore from snapshot
    pub fn restore(&mut self, snapshot: DiscreteMemorySnapshot) {
        self.config = snapshot.config;
        self.columns = snapshot.columns;
        self.prev_active_columns = snapshot.prev_active_columns;
        self.prev_active_cells = snapshot.prev_active_cells;
        self.prev_predicted_cells = snapshot.prev_predicted_cells;
        self.prev_predicted_columns = snapshot.prev_predicted_columns;
        self.anomaly_history = snapshot.anomaly_history;
        self.step = snapshot.step;
        self.rng = fastrand::Rng::with_seed(snapshot.rng_seed);
        self.segment_counter = snapshot.segment_counter;
    }
}

fn empty_sdr() -> SDR {
    SDR::empty(0)
}

/// Snapshot for discrete memory
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscreteMemorySnapshot {
    pub config: DiscreteMemoryConfig,
    pub columns: Vec<MiniColumn>,
    pub prev_active_columns: SDR,
    pub prev_active_cells: Vec<usize>,
    pub prev_predicted_cells: Vec<usize>,
    #[serde(default = "empty_sdr")]
    pub prev_predicted_columns: SDR,
    pub anomaly_history: VecDeque<f32>,
    pub step: u64,
    pub rng_seed: u64,
    pub segment_counter: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sdr_operations() {
        let a = SDR::new(vec![0, 1, 2, 3], 10);
        let b = SDR::new(vec![2, 3, 4, 5], 10);

        assert_eq!(a.density(), 4);
        assert_eq!(b.density(), 4);
        assert_eq!(a.overlap(&b), 2);
        assert!((a.jaccard(&b) - 2.0 / 6.0).abs() < 0.001);
        assert!((a.jaccard_distance(&b) - 4.0 / 6.0).abs() < 0.001);
    }

    #[test]
    fn test_discrete_memory_creation() {
        let config = DiscreteMemoryConfig::default();
        let memory = DiscreteSequenceMemory::new(config, 42).unwrap();
        assert_eq!(memory.columns.len(), 2048);
        assert_eq!(memory.config.active_bits, 40);
    }

    #[test]
    fn test_discrete_tick() {
        let config = DiscreteMemoryConfig {
            num_columns: 100,
            sdr_dimensions: 100,
            active_bits: 10,
            activation_threshold: 8,
            global_inhibition: 10,
            ..Default::default()
        };
        let mut memory = DiscreteSequenceMemory::new(config, 42).unwrap();

        let input = SDR::new(vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9], 100);
        let output = memory.tick(&input);

        assert_eq!(output.active_columns.density(), 10);
        assert!(output.anomaly_score >= 0.0);
    }

    fn small_config() -> DiscreteMemoryConfig {
        DiscreteMemoryConfig {
            num_columns: 128,
            sdr_dimensions: 128,
            active_bits: 10,
            global_inhibition: 10,
            activation_threshold: 8,
            cells_per_column: 8,
            min_synapses: 5,
            ..Default::default()
        }
    }

    #[test]
    fn test_active_columns_follow_the_input_sdr() {
        let mut memory = DiscreteSequenceMemory::new(small_config(), 42).unwrap();
        let a = SDR::new((0..10).collect(), 128);
        let b = SDR::new((60..70).collect(), 128);

        let out_a = memory.tick(&a);
        let out_b = memory.tick(&b);
        let out_a2 = memory.tick(&a);

        assert_eq!(out_a.active_columns.density(), 10);
        assert_eq!(out_a.active_columns, out_a2.active_columns);
        assert_ne!(out_a.active_columns, out_b.active_columns);
        assert_eq!(out_a.active_columns.overlap(&out_b.active_columns), 0);
    }

    #[test]
    fn test_repeated_sequence_lowers_anomaly_then_novel_input_raises_it() {
        let mut memory = DiscreteSequenceMemory::new(small_config(), 42).unwrap();
        let a = SDR::new((0..10).collect(), 128);
        let b = SDR::new((20..30).collect(), 128);
        let c = SDR::new((40..50).collect(), 128);
        let novel = SDR::new((100..110).collect(), 128);

        let mut first_pass = 0.0;
        let mut last_pass = 1.0;
        for round in 0..12 {
            let mut round_anomaly = 0.0;
            for input in [&a, &b, &c] {
                round_anomaly += memory.tick(input).anomaly_score;
            }
            round_anomaly /= 3.0;
            if round == 0 {
                first_pass = round_anomaly;
            }
            last_pass = round_anomaly;
        }

        assert!(
            last_pass < first_pass,
            "anomaly did not fall: {first_pass} -> {last_pass}"
        );
        assert!(
            last_pass < 0.3,
            "learned sequence still anomalous: {last_pass}"
        );

        let novel_anomaly = memory.tick(&novel).anomaly_score;
        assert!(
            novel_anomaly > last_pass + 0.3,
            "novel input not surprising: {novel_anomaly} vs {last_pass}"
        );
    }

    #[test]
    fn test_predicted_columns_are_populated_after_learning() {
        let mut memory = DiscreteSequenceMemory::new(small_config(), 42).unwrap();
        let a = SDR::new((0..10).collect(), 128);
        let b = SDR::new((20..30).collect(), 128);
        for _ in 0..8 {
            memory.tick(&a);
            memory.tick(&b);
        }
        // After A, the memory should predict the columns that B activates.
        let after_a = memory.tick(&a);
        assert!(
            after_a.predictive_columns.density() > 0,
            "no columns predicted"
        );
        let b_columns = memory.tick(&b).active_columns.clone();
        assert!(
            after_a.predictive_columns.overlap(&b_columns) > 0,
            "prediction does not match the next input"
        );
        assert!(memory.predicted_columns().density() > 0);
    }

    #[test]
    fn test_predictive_context_confidence_tracks_prediction() {
        let mut memory = DiscreteSequenceMemory::new(small_config(), 42).unwrap();
        let a = SDR::new((0..10).collect(), 128);
        let fresh = memory.get_predictive_context(64);
        assert_eq!(fresh.confidence, 0.0);
        for _ in 0..10 {
            memory.tick(&a);
        }
        let learned = memory.get_predictive_context(64);
        assert!(
            learned.confidence > 0.5,
            "confidence {}",
            learned.confidence
        );
        assert!(learned.anomaly_score < 0.5);
    }

    #[test]
    fn test_discrete_snapshot() {
        let config = DiscreteMemoryConfig::default();
        let mut memory = DiscreteSequenceMemory::new(config, 42).unwrap();

        for _ in 0..5 {
            let input = SDR::new(vec![0, 1, 2], 2048);
            memory.tick(&input);
        }

        let snap = memory.snapshot();
        assert_eq!(snap.step, 5);

        let mut memory2 = DiscreteSequenceMemory::new(DiscreteMemoryConfig::default(), 0).unwrap();
        memory2.restore(snap);
        assert_eq!(memory2.step, 5);
    }
}
