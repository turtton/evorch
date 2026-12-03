# Model routing guide

This guide helps you choose which model to give each evorch role. Start from
the work a role does, then pick the model that suits that work among the models
you can actually use. It is a reference for choosing, not a list of settings:
what your installed evorch accepts is always the final word.

evorch asks a model to do very different jobs. A model that is excellent at
long, tool-heavy implementation may be wasted on reading code, and a fast,
inexpensive model may be a poor judge of someone else's work. Splitting the
roles lets each job use a model that fits it. Nothing requires you to split
them: one model for every role is a perfectly good start.

## What each role needs

| Role | What it does | What to look for in a model |
|---|---|---|
| Orchestrator | Breaks a request down, delegates, combines the results and decides when to stop. It rarely implements anything itself. | Steady judgment and tool choice over a long context. |
| Explorer | Finds the relevant places in local code and reports them briefly with evidence. | Fast and inexpensive reading and searching. Deep reasoning is not the priority. |
| Planner | Turns a requirement into implementation boundaries, an order of dependencies and conditions that can be verified. | Reasoning and the ability to notice what is missing. Prefer these over speed. |
| Worker | Changes code, uses tools, runs tests and repairs failures. | Reliable tool use and recovery from failures. See the `quick` category below. |
| Reviewer | Checks a plan or an implementation against the requirements on its own and looks for counterexamples. | Strong reasoning. For a final review, a different model family from the Worker's is preferable when you have one, but you have to configure it; it is not automatic. |
| Advisor | Compares hypotheses, options and trade-offs before a decision. It runs nothing and does not give pass/fail verdicts. | Analytical strength. It is not a replacement for a Reviewer. |
| WebResearcher | Collects outside material, cross-checks sources and summarizes. It is different from searching local code. | Good with sources and summaries. |
| MultimodalLooker | Reads images and screens, and separates what is observed from what is guessed. | Image input and visual understanding. It does not generate images. |
| Evaluator | Compares configurations using real threads and evaluation results. | Reading evidence, making reproducible comparisons and using the evaluation tools correctly. |

### The `quick` category

`quick` is not a role. It is a category of the Worker, meant for routine work
whose steps and pass conditions are already settled. That makes it a good place
to try a lower-latency, lower-cost model.

Be careful, though: the Worker's `quick` assignment is also used for other
internal jobs, such as reviewing whether a web or upload request should be
allowed, generating thread titles and learning. Do not give up the quality of
those judgments only to save cost or time.

### Reviewers

A review of a plan and a final review of an implementation are different jobs.
A final review of a Worker's work uses the final-review candidates configured
on the Worker's side, not an automatically chosen different model. evorch
compares route names only: if a candidate has the same route name as one in the
Worker's effective chain, it warns and still uses it. A different route name
can point to the same model without a warning; evorch does not infer model
families. Choosing a different model family for the final review is therefore
a recommendation that you set up yourself, and evorch does not guarantee it.
Shell and file-access permission reviews use the Reviewer's `tool-execution`
category. When a second model family is available, configure it as the
Worker's final-review candidate so that the review does not share the Worker's
blind spots.

## Choosing in practice

- Start with one model that you can use well and assign it to every role. Split
  the roles later, when a particular job is too slow, too expensive or not good
  enough.
- Spend on the roles where mistakes are costly or hard to notice: Planner,
  Reviewer and Worker. Save on the roles that mostly read or search: Explorer,
  and sometimes WebResearcher.
- Prefer models you have verified, such as ones you have used successfully or
  measured, over a model that only sounds suited on paper.
- Only models that are available in your setup can be chosen. If a model or
  provider is missing, pick the closest alternative that you do have.
- A role you have already configured stays as it is. Setting up routing for the
  missing roles never overwrites your existing choices.

## One author's configuration, as an example

This is one person's setup, shown as an example of how the roles can be
divided. It is not a recommendation and your needs may differ.

- A Claude-family model, used through a Claude subscription, serves the
  Orchestrator, the default Worker, the Advisor and the Evaluator.
- A GPT/Codex-family model, used through a Codex subscription, serves the
  Explorer, the Planner, the default Reviewer, the WebResearcher and the
  MultimodalLooker.
- The `quick` category of the Worker uses a GPT-family model, while the default
  Worker is a Claude-family model.
- The final-review candidates set for the Claude-family default Worker are
  GPT-family models, so its work is checked by a different family. The author
  configured this on purpose; evorch would have used the same family if it had
  been set that way.

If you have no subscription, the same two families can also be used through the
Anthropic API (Claude) and the OpenAI API (GPT/Codex). That is an alternative
for you, not part of this author's setup.

This is only one arrangement. A single provider works as well. The best
assignment for you depends on the models you can reach and on what you measure.
