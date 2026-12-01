# Offline fast/main routing corpus

`prompts.json` contains 300 distinct English prompts: 150 `fast_ok`, 150
`main_needed`. IDs are stable. The stored order is a fixed Python
`random.Random(20260221)` shuffle of the original fast and main lists. This
order is the prequential stream; the experiment never sorts it by label.

## Label rubric

Labels are assigned by the author using this rubric, **not model-judged**.
No prompt has been sent to either an actual fast or main LLM.

- **fast_ok**: short factual lookups, definitions, simple conversions,
  greetings, single-step formatting, or simple arithmetic. One short,
  unambiguous answer or mechanical transformation suffices.
- **main_needed**: multi-step reasoning, code writing/debugging,
  design/planning, long-form writing, ambiguous or multi-part requests,
  or math word problems. A superficially short request can require a main
  model (e.g. “Debug a Rust deadlock.” or “Is it safe?”).

Domains include language, geography, science, finance, infrastructure,
software, law, medicine, arts, and daily planning. Keyword traps deliberately
appear on both sides: entity extraction, graph analysis, tool selection,
classification, and confidence requests can be complex. “Explain” can be a
trivial definition. Ten long prompts ask only for an uppercase transformation;
ten multi-part prompts start with a trivial task before requesting hard work.
The long padding examples are synthetic stress cases, not natural conversation.
Rubric labels represent intended complexity, not proven capabilities of any
specific model.

## Reproduce

From the repository root:

```sh
cargo run -p spec-ai --features spec-ai-config/bundled -- \
  experiment routing --out target/routing-experiment.md
```

The command prints a summary and writes Markdown plus
`target/routing-experiment.json`. No network or model files are used.
The dataset is compiled into the binary so running from another working
directory does not change input selection.
`spec-ai-cli` is the CLI library package; the runnable binary belongs to
`spec-ai`, so `cargo run -p spec-ai-cli` has no bin target.

## Representation and protocol

The existing `spec-ai-core/src/embeddings.rs` wraps an embeddings API; its
Cargo features provide no usable offline embedding model. This harness uses
deterministic 256-dimensional signed FNV-1a feature hashing: lowercase
alphanumeric word unigrams and adjacent word bigrams, plus Unicode character
trigrams of the lowercase prompt including punctuation and whitespace.
Each occurrence adds +1 or -1, with sign from hash bit 63 and index from
hash modulo 256. Feature namespaces are `u:`, `b:`, `c:`. Vectors are L2
normalized. Logistic regression and cortex receive exactly the same vectors.
This is a lexical control, **not a semantic embedding**.

Five fixed seeds `[42, 137, 2025, 8675309, 314159]` use SplitMix64 and
Fisher–Yates shuffling for deterministic stratified 70/30 splits
(105 train and 45 test per label). Both offline learners train for ten
shuffled epochs, using the same order. Logistic SGD has learning rate 0.3,
L2 weight decay 0.001, an unregularized bias, and zero initialization.
The observer uses its default configuration except the seed and two routes.
Train labels are fast=0 and main=1. Supervised `train_route` alone is used:
there is no reward-modulated training in this control.

The heuristic mirrors `AgentCore` in
`crates/spec-ai-core/src/agent/core/goals.rs:76–116,492–517`.
It assumes fast reasoning and a fast provider are enabled, applies the
default `fast_model_tasks` allowlist (entity extraction, graph analysis,
decision routing, tool selection, confidence scoring; **not summarization**),
and routes fast only when a permitted keyword is detected and complexity
is at most 0.6. Complexity is
`0.6·min(words/120,1) + 0.3·min((and+then clauses)/4,1) + 0.1·min(newlines/5,1)`.
Clause matching is case-sensitive and keyword matching is lowercase substring
matching, exactly as in core. A disabled/missing fast provider would instead
make this baseline always-main.

Offline evaluation supplies no test labels. Online learners start fresh,
predict each example in the stored order once, and only then train on its
label. All ties and unhealthy/invalid cortex readouts choose main.
Windows contain 50 prompts. Observe latency is measured as actual wall
time around the API call, including stub overhead.

Wrong-fast/all is the number of main-needed prompts sent fast divided by
all prompts. JSON also gives wrong-fast conditional on main-needed.
Costs are fast=1, main=10, wrong-fast=11 including a main retry. Assuming
main always yields an acceptable answer, cost/acceptable is total cost
divided by prompts. Accuracy is agreement with rubric labels, not
measured model-answer quality. Reports use mean ± sample std across seeds.
The offline decision gate is cortex mean cost < heuristic mean cost and
<= logistic mean cost + one logistic cost std.

## Limitations

Synthetic, author-assigned balanced labels are not an answer-quality study.
Lexical/template overlap across train and test can overstate generalization;
there is no domain-held-out evaluation. Long padding prompts can create
easy artifacts. The five test sets overlap, so standard deviations are not
independent confidence intervals. Online order is identical across seeds
and logistic initialization is deterministic, so online logistic std is zero.
Main's quality ceiling and retry success are cost-model assumptions. These
results cannot justify enabling production routing without real
fast/main answer comparisons on independently labeled prompts.

The observer stub returns unhealthy signals; the harness reports health
and uses main fallback rather than pretending a tie is learned routing.
Rerun after observer implementation changes. Timing varies by host/load.
