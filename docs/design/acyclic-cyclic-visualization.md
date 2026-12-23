# Acyclic vs. Cyclic Agent Visualization — UX & Diagram Specification

> **Issue**: #120 — UX layer for digestible real-time views of feedforward vs. recurrent agent behavior  
> **Foundation**: `crates/spec-ai-otel/src/dataflow.rs` (`DataflowGraph::from_captured_spans`)  
> **Prototype**: `crates/spec-ai-monitor/src/dataflow.rs`, `theme.rs`, `views.rs`, `model.rs`, `main.rs`

## 1. Problem & Design Goal

Modern agent turns in `spec-ai` mix two fundamentally different execution patterns:

1. **Acyclic (Feedforward) pipelines** — deterministic, bounded, left-to-right data transformations (e.g., `memory.recall` → `prompt.build`, `policy.check`, `graph.evaluate` → `cortex.reward`).
2. **Cyclic (Recurrent) feedback loops & stateful memory** — iterative model/tool loops (`model.loop` ↔ `transcript.update`), safety budgets, workspace file mutations, and persistent stores whose behavior depends on history and temporal settling.

Flattening both into a single span waterfall or a single force-directed graph hides feedback cycles, obscures which persistent store mediated a loop, and makes it hard to tell whether a loop converged cleanly or oscillated.

This specification defines **three separable, synchronized views** derived directly from `spec_ai_otel::dataflow::DataflowGraph` (zero drift with runtime OpenTelemetry capture):

| View | Mental Model | Primary Question Answered |
|---|---|---|
| **Dataflow Diagram** | **Structure** | What is the acyclic spine, where are the recurrent back-edges, and where do external boundaries sit? |
| **State-Transition Diagram** | **Memory** | Which persistent stores mutated, in what order, and which triggers drove each cycle? |
| **Temporal Settling Sequence** | **Timing** | Which steps ran in fixed-step bounded latency vs. multi-iteration settling loops? |

---

## 2. Dataflow Diagram Specification (Structure View)

### 2.0 Theme-Driven Semantic Palette

All monitor UI surfaces and SVG diagrams derive their colors from the active [`Theme`](../../crates/spec-ai-monitor/src/theme.rs) (selectable live via `POST /action/theme` across all 10 built-in themes: **Tokyo Night** [default], **Catppuccin Mocha**, **Dracula**, **Nord**, **Gruvbox Dark**, **Solarized Dark**, **One Dark Pro**, **Rosé Pine**, **Synthwave '84**, and **GitHub Dark**).

| Semantic Role | CSS Custom Property | `Theme` Field | Tokyo Night | Dracula |
|---|---|---|---|---|
| **Feedforward (acyclic)** | `--green` | `theme.green` | `#9ece6a` | `#50fa7b` |
| **Recurrent (cyclic)** | `--magenta` | `theme.magenta` | `#bb9af7` | `#ff79c6` |
| **Boundary** | `--cyan` | `theme.cyan` | `#7dcfff` | `#8be9fd` |
| **Ambiguous** | `--fg-muted` | `theme.fg_muted` | `#565f89` | `#6272a4` |
| **Selected / Highlight** | `--fg-primary` | `theme.fg_primary` | `#c0caf5` | `#f8f8f2` |
| **Canvas / Node Fills / Borders** | `--bg-primary`, `--bg-secondary`, `--bg-tertiary`, `--border` | `bg_primary`, `bg_secondary`, `bg_tertiary`, `border` | `#1a1b26` / `#24283b` / `#292e42` / `#3b4261` | `#282a36` / `#21222c` / `#343746` / `#44475a` |

### 2.1 Edge Visual Encoding

Every `DataflowEdge` in `DataflowGraph::edges` is encoded by its `EdgeKind`:

| `EdgeKind` | Direction & Geometry | Stroke Color | Style | Annotations |
|---|---|---|---|---|
| `Feedforward` | Left-to-right cubic Bezier | `theme.green` (`--green`) | Solid (`stroke-width: 2`), green arrowhead | Optional `×N` count if > 1 |
| `Recurrent` | Curved back-edge routed below/above spine (or top self-loop) | `theme.magenta` (`--magenta`) | Dashed (`stroke-dasharray: 6 4`, `stroke-width: 2`), magenta arrowhead | `via:<state>` when state-mediated, plus `×N` count |
| `Boundary` | Left-to-right cubic Bezier crossing external perimeter | `theme.cyan` (`--cyan`) | Solid (`stroke-width: 2`), cyan arrowhead | External boundary transition |

### 2.2 Node Visual Encoding

Every `DataflowNode` in `DataflowGraph::nodes` is encoded by its `DataflowKind`:

| `DataflowKind` | Shape & Border | Stroke | Fill | Metadata Displayed |
|---|---|---|---|---|
| `Feedforward` | Rounded rectangle (`rx=8`, single border) | `theme.green` (`--green`) | `theme.bg_tertiary` (`--bg-tertiary`) | Node name, `feedforward · ×N · XX.Xms` |
| `Recurrent` | Pill / double-ring (`rx=22` outer + dashed inner ring) | `theme.magenta` (`--magenta`) | `theme.bg_tertiary` (`--bg-tertiary`) | Node name, `recurrent · ×N · XX.Xms` |
| `Boundary` | Double-bordered badge (`rx=6` outer + inner frame) | `theme.cyan` (`--cyan`) | `theme.bg_tertiary` (`--bg-tertiary`) | Node name, `boundary · ×N · XX.Xms` |
| `Ambiguous` | Dashed rectangle (`stroke-dasharray: 4 3`) | `theme.fg_muted` (`--fg-muted`) | `theme.bg_secondary` (`--bg-secondary`) | Node name, `ambiguous · ×N · XX.Xms` |

Selected nodes receive a bright high-contrast outer halo (`theme.fg_primary`, `stroke-width: 2.5`) synchronized across all views.

### 2.3 Topological Layout Rules

1. Compute left-to-right topological layers using only forward-oriented edges (`Feedforward`, `Boundary`, and forward `Recurrent` entries ordered by first appearance in `DataflowGraph::sequence`).
2. Exclude back-edges (`to_order <= from_order`) and self-loops from rank calculation so cycles never collapse the acyclic spine.
3. Route recurrent back-edges as smooth curved arcs below the spine with staggered sag offsets so overlapping feedback loops remain legible.

---

## 3. State-Transition Diagram Specification (Memory View)

The State-Transition Diagram isolates the **cyclic / stateful half** of execution so operators can inspect memory mutations independently of call hierarchy.

### 3.1 Persistent State Nodes

State nodes are collected from:
- `DataflowGraph::transitions` (`from_state`, `to_state`)
- `DataflowGraph::nodes` (`state`, `reads`, `writes`)

Canonical `spec-ai` persistent state stores include:
- `ToolLoopTranscript` — growing conversation & tool-call transcript inside the agent loop
- `RunSafetyBudget` — policy / approval / token / step safety budget
- `DuckDB.messages` — persisted session history in DuckDB
- `KnowledgeGraph` — semantic entity/relation graph synced across turns
- `CortexSNN` — spiking neural network / reward feedback state
- `WorkspaceFS` — external filesystem mutated by tools

### 3.2 Visual Encoding

- **Mutated state nodes** (`touch_count > 0`): Pill containers (`rx=20`), `theme.magenta` (`--magenta`) border, `theme.bg_tertiary` (`--bg-tertiary`) fill, subtitle `<N> transition(s)`.
- **Read-only state stores** (`touch_count == 0`, present via `reads`): Pill containers with `theme.cyan` (`--cyan`) border, `theme.bg_secondary` (`--bg-secondary`) fill, subtitle `read-only store`.
- **Directed transition arcs**: Curved quadratic Bezier arcs (pulled slightly toward center) or dashed top self-loops for `State -> State` updates in `theme.magenta` (highlighted in `theme.fg_primary` when selected), annotated with `<trigger>` and `(×N)` when repeated across iterations.
- **Empty-state handling**: If a trace has no persistent state keys and zero `StateTransition` records, the view renders an explicit empty-state panel:
  - When no recurrent nodes or edges are present: *"Purely acyclic trace — no persistent state stores or state transitions recorded."*
  - When recurrent flow exists without named state attributes: *"Recurrent flow detected — no named persistent state stores or transitions recorded."*

---

## 4. Sequence / Temporal Settling Diagram Specification (Timing View)

The Temporal Settling Sequence Diagram renders execution along a shared horizontal time axis (`0ms` → total trace duration) with one swimlane per logical component (ordered by first appearance).

### 4.1 Visual Encoding

- **Feedforward spans** (`DataflowKind::Feedforward`): Solid `theme.green` (`--green`) bounded latency bars; right-hand status column displays `fixed-step`.
- **Recurrent spans** (`DataflowKind::Recurrent`): `theme.magenta` (`--magenta`) bars stamped with 1-based iteration badges (`#1`, `#2`, ...). Successive iterations on the same recurrent swimlane are linked by dashed `theme.magenta` feedback arcs above the bars. Repeated feedforward spans render as independent `theme.green` bars without recurrent feedback arcs.
- **Boundary spans** (`DataflowKind::Boundary`): Solid `theme.cyan` (`--cyan`) latency bars; right-hand status displays `boundary`.
- **Ambiguous spans** (`DataflowKind::Ambiguous`): Muted `theme.fg_muted` (`--fg-muted`) latency bars.
- **Settling status indicator**:
  - `fixed-step` — single-pass acyclic execution
  - `settled (N iters)` — recurrent loop whose final step has `SequenceStep::settled == true`
  - `unsettled (N)` — active or truncated recurrent loop that has not yet settled

---

## 5. Layering & Linking Guidance

To prevent visual collapse into a single noisy diagram, **Structure**, **Memory**, and **Timing** remain strictly separated at the canvas level while sharing a single synchronized selection cursor:

1. **Dedicated View Tabs** on the selected trace panel:
   - `Waterfall` (default — preserves existing `spec-ai-monitor` behavior)
   - `Dataflow` (Structure SVG)
   - `State Machine` (Memory SVG)
   - `Settling Sequence` (Timing SVG)
   - `Linked` (Multi-pane stacked layout showing Structure + Memory + Timing together)
2. **Synchronized Cursor (`selected_span_id`)**:
   - Stored in `AppState` (`InnerState::selected_span_id: Option<String>`) and updated via `POST /action/select-span` (`span_id=<id>`).
   - Clicking a node in **Dataflow**, a state/transition in **State Machine**, a latency bar in **Settling Sequence**, a row in **Waterfall**, or a pill in the synchronized span selector updates `selected_span_id` and re-renders all visible views in lockstep.
   - A compact single-line **Span Inspector** displays the active span's node name, `span_id`, `DataflowKind`, iteration index, settling status, and duration.
3. **Summary Badges**:
   - Always visible above the active trace view: Feedforward (`nodes · edges`), Recurrent (`nodes · edges`), Boundary (`nodes · edges`), and State transitions count.

---

## 6. Example Wireframes & Static Mocks

### 6.1 Sample Captured Agent Trace (`sample-agent-turn-001`)

A realistic 2-iteration agent turn (available via one-click **"Load sample trace"** in `spec-ai-monitor`):

| Span ID | Parent | Span Name | `dataflow.kind` | `otel.kind` | Start (ms) | Dur (ms) | Reads / Writes | State & Trigger |
|---|---|---|---|---|---:|---:|---|---|
| `sp-01` | — | `memory.recall` | `feedforward` | `internal` | 0 | 18 | R: `DuckDB.messages, KnowledgeGraph` | — |
| `sp-02` | `sp-01` | `prompt.build` | `feedforward` | `internal` | 20 | 12 | R: `ToolLoopTranscript` | — |
| `sp-03` | `sp-02` | `model.loop` | `recurrent` | `client` | 35 | 145 | R: `ToolLoopTranscript, RunSafetyBudget` / W: `ToolLoopTranscript` | `ToolLoopTranscript` (`llm_tool_call`) |
| `sp-04` | `sp-03` | `policy.check` | `feedforward` | `internal` | 185 | 9 | R/W: `RunSafetyBudget` | `RunSafetyBudget` (`policy_allow`) |
| `sp-05` | `sp-04` | `tool.execute` | `boundary` | `client` | 198 | 42 | R/W: `WorkspaceFS` | `WorkspaceFS` (`tool_fs_read`) |
| `sp-06` | `sp-05` | `transcript.update` | `recurrent` | `internal` | 244 | 8 | R/W: `ToolLoopTranscript` | `ToolLoopTranscript` (`append_tool_result`) |
| `sp-07` | `sp-06` | `model.loop` | `recurrent` | `client` | 258 | 122 | R: `ToolLoopTranscript, RunSafetyBudget` / W: `ToolLoopTranscript` | `ToolLoopTranscript` (`llm_final_answer`) |
| `sp-08` | `sp-07` | `graph.evaluate` | `feedforward` | `internal` | 386 | 26 | R/W: `KnowledgeGraph` | `KnowledgeGraph` (`graph_sync`) |
| `sp-09` | `sp-08` | `cortex.reward` | `feedforward` | `internal` | 416 | 14 | W: `CortexSNN` | `CortexSNN` (`reward_signal`) |

### 6.2 View 1 — Dataflow Diagram (Mermaid Mock)

```mermaid
flowchart LR
    MR["memory.recall<br/>feedforward · ×1 · 18ms"]
    PB["prompt.build<br/>feedforward · ×1 · 12ms"]
    ML(["model.loop<br/>recurrent · ×2 · 267ms"])
    PC["policy.check<br/>feedforward · ×1 · 9ms"]
    TE[["tool.execute<br/>boundary · ×1 · 42ms"]]
    TU(["transcript.update<br/>recurrent · ×1 · 8ms"])
    GE["graph.evaluate<br/>feedforward · ×1 · 26ms"]
    CR["cortex.reward<br/>feedforward · ×1 · 14ms"]

    MR -->|feedforward| PB
    PB -->|feedforward| ML
    ML -->|feedforward| PC
    PC -->|boundary| TE
    TE -.->|recurrent| TU
    TU -.->|"recurrent (via:ToolLoopTranscript)"| ML
    ML -->|feedforward| GE
    GE -->|feedforward| CR
```

### 6.3 View 2 — State-Transition Diagram (Mermaid Mock)

```mermaid
stateDiagram-v2
    ToolLoopTranscript --> RunSafetyBudget : policy_allow
    RunSafetyBudget --> WorkspaceFS : tool_fs_read
    WorkspaceFS --> ToolLoopTranscript : append_tool_result
    ToolLoopTranscript --> ToolLoopTranscript : llm_final_answer
    ToolLoopTranscript --> KnowledgeGraph : graph_sync
    KnowledgeGraph --> CortexSNN : reward_signal
```

### 6.4 View 3 — Temporal Settling Sequence (ASCII Wireframe)

```text
Timing — Temporal Settling Sequence (Total: 430.0ms · 9 steps · 8 swimlanes)
                    0ms       108ms      215ms      323ms      430ms
                    |          |          |          |          |
memory.recall       [==]                                           fixed-step
prompt.build          [=]                                          fixed-step
model.loop             [===== #1 =====]·····[==== #2 ====]         settled (2 iters)
policy.check                           [=]                         fixed-step
tool.execute                            [===]                      boundary
transcript.update                            [=]                   settled (1 iters)
graph.evaluate                                            [==]     fixed-step
cortex.reward                                                [=]   fixed-step
```

### 6.5 Linked Multi-Pane Layout Wireframe

```text
+------------------------------------------------------------------------------+
| Trace view — spec-ai                                                         |
| [Waterfall] [Dataflow] [State Machine] [Settling Sequence] [*Linked*]        |
| [Feedforward: 5 nodes · 5 edges] [Recurrent: 2 nodes · 6 edges]              |
| [Boundary: 1 nodes · 1 edges]    [State transitions: 7]                      |
+------------------------------------------------------------------------------+
| Spans: [memory.recall] [prompt.build] [*model.loop #1*] [policy.check] ...   |
| Selected span: model.loop (sp-03) · flow=recurrent · iter #1 (in-loop) 145ms |
+------------------------------------------------------------------------------+
| [ SVG 1: Structure — Dataflow Graph (model.loop highlighted)               ] |
+------------------------------------------------------------------------------+
| [ SVG 2: Memory — Persistent State Transitions (ToolLoopTranscript active) ] |
+------------------------------------------------------------------------------+
| [ SVG 3: Timing — Temporal Settling Sequence (sp-03 bar #1 highlighted)    ] |
+------------------------------------------------------------------------------+
```
