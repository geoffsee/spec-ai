# Bootstrap Self Process

This document maps the current bootstrap-self flow and plugins in `spec-ai`.

## Pipeline Control Flow

```mermaid
flowchart TD
  A["CLI /init or BootstrapSelf::run_with_plugins"] --> B["Resolve repo root + session context"]
  B --> C["Register rust-cargo and universal-code"]
  C --> D{Explicit plugin list?}
  D -->|yes| E["Load plugins by name"]
  D -->|no| F["Auto-enable plugins via should_activate"]
  E --> G["Active plugin set"]
  F --> G
  G --> H["Run each plugin in order"]
  H --> I["Aggregate node/edge counts, phases, metadata; keep first root node"]
  I --> J["Return BootstrapOutcome to CLI"]
```

## Plugin Responsibilities and Graph Writes

```mermaid
graph TD
  subgraph "Rust-Cargo Plugin"
    rc_repo["Repository Entity: name, version, edition, dependency counts"]
    rc_comp["Component Entity xN: path + stats + sampled files"]
    rc_doc["RepositoryDocument Fact xM: path + preview + size"]
    rc_manifest["CargoManifest Concept: deps/dev-deps/build-deps/features"]
    rc_comp -->|PART_OF| rc_repo
    rc_doc -->|RELATES_TO documents| rc_repo
    rc_manifest -->|DEPENDS_ON builds| rc_repo
  end

  subgraph "Universal-Code Plugin"
    uc_repo["Repository Entity: intent, languages, frameworks, complexity"]
    uc_comp["Component Entity xN: type + path"]
    uc_doc["Documentation Fact xK: title + path"]
    uc_comp -->|PART_OF component_of| uc_repo
    uc_doc -->|RELATES_TO documents| uc_repo
  end
```

## Plugin Behavior Details

- `rust-cargo`
  - Activates when `Cargo.toml` exists.
  - Phases: survey layout, index docs/specs, extract Cargo manifest, link graph.
  - Limits: components capped at 12, documents at 8; samples up to 5 files per component.
  - Outputs: repository node plus component, document, and manifest nodes with typed edges.

- `universal-code`
  - Activates when a VCS marker, code files, or common manifests are present.
  - Phases: classify files, intent analysis, semantic analysis, build knowledge graph.
  - Limits: scans up to 1000 files, caps components at 15 and documents at 8; ignores common build/cache directories.
  - Outputs: repository and component/document nodes and writes a `.SPEC-AI.md` summary to the repo root.

- `/refresh`
  - Re-runs bootstrap in refresh mode.

## Data Aggregation Notes

- `BootstrapSelf` keeps the first plugin's `root_node_id` as the repository identifier in the final `BootstrapOutcome`, but each plugin writes its own repository node to the graph.
- Node/edge counts in the outcome are totals across all plugins; phases are concatenated in plugin execution order.
