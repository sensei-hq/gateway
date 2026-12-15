---
title: Eval Harness
doctype: feature
module: orchestrator
status: implemented
source: crates/eval-harness/src
---

# Eval Harness

An agent evaluation harness (gh#110). It runs `AgentExample`s — a case id,
task payload (`dict`), task prompt, system prompt, kind, routing tag (`via`),
and model — through a caller policy, and reports per-attempt USD, latency,
and token figures.

`run` maps each example through the policy closure (example + attempt index →
`MockOutcome`) and times it with an injected clock (`now_ns`), so a recorded
run replays deterministically: the harness itself reads no clock and rolls
no RNG. Every attempt folds into an `Attempt` (latency, input/output tokens,
cost, ok) with per-example aggregates in an `ExampleReport` and grand totals
in a `RunReport`.

## Scenarios

```gherkin
Feature: Eval harness
  Scenario: Examples run through a policy into a report
    Given examples with attempts_per_example set
    When run executes with an injected clock
    Then each example yields an ExampleReport of per-attempt figures and the run yields a RunReport of grand totals

  Scenario: An empty output counts as a failure
    Given a policy that returns an empty output for an attempt
    When the attempt folds
    Then it is recorded as not ok with an "empty output" error and counted in failures

  Scenario: Replay is deterministic
    Given a recorded now_ns sequence
    When the same examples run again under the same clock
    Then latencies and totals are identical
```

## Notes

- The policy shape is a closure over `MockOutcome`; a live policy that calls
  the gateway uses the same shape with no harness change.
- `index_terms` maps examples to sherlock-style search terms for a future
  ingestion. This crate is standalone (no orchestrator dependency); it is
  grouped here because it evaluates agents.
