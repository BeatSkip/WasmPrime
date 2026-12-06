# Subagent model notes — this project's execution

Date: 2026-12-06. Facts below are from this Vibe install's model catalog
(`~/.vibe/model_catalog_cache.json`); role assignments are the controller's judgment
for the P0/P1 plan in `plans/2026-12-06-boot-scan-unblock.md`.

| model id | catalog label | context | vision | notes from the catalog |
| --- | --- | --- | --- | --- |
| `zai-glm-5-3` | GLM 5.3 (Mistral Hosted) | 1M | **no** | "Z.ai's flagship model for complex software engineering and agentic tasks"; session runs it with `thinking = max` |
| `deepseek-v4-1-flash-1017` | DeepSeek V4.1 Flash (Mistral Hosted) | 1M | yes | "Flash" tier: the fast/cheap lane; function calling on |
| `mistral-large-4-0` | Mistral Large 4 | 1M | yes | "Mistral's flagship model for agentic and coding use cases"; `recommended = true` |

All three: 1M context, function calling, chat completion.

## Strengths and limitations as used here

**GLM 5.3 — the integration implementer.**
Strengths: long-context multi-file engineering, agentic tool use, flagship-tier code
work; best fit for the service-layer tasks (census types across `svc.rs`/`prime-cli`/
`prime-wasm`, the guest-memory contracts of `_wfindfirst`, feed-driven identity).
Limitations: **no vision** — it can never be given a screenshot or a capture, so it is
excluded from any P3 reference-capture work by construction; as a flagship it is not the
cheapest lane, so mechanical transcription on it is waste.

**DeepSeek V4.1 Flash — the transcription implementer.**
Strengths: fast, cheap, function calling, vision; right lane when the plan text already
carries the complete code (types, signatures, test bodies) and the work is
transcription-plus-testing: the feed module, the workspace copy, doc re-baselines.
Limitations: cheap models take more turns on multi-step work and the plan's warning
about turn count applies — it gets the batches whose briefs are complete, and it will be
escalated (fix-loop: one tier up, to GLM 5.3) if it stalls.

**Mistral Large 4 — the reviewer.**
Strengths: the most capable model available, agentic-coding flagship, vision, the
catalog's recommended default; judgment is what reviews and the final whole-branch
review buy.
Limitations: the most expensive lane — spending it on mechanical implementation would
be waste; it is reserved for the review seats and (when P3 arrives) anything that needs
to look at a rendered screen.

## Where each is used (owner capped the pool at 8 subagents)

| subagent | model | work |
| --- | --- | --- |
| `impl-a-census` | GLM 5.3 | plan Tasks 1, 2, 5 — census + report + wall tripwire |
| `impl-b-feed-vfs` | DeepSeek V4.1 Flash | plan Tasks 3, 4 — feed module + workspace VFS |
| `impl-c-find-files` | GLM 5.3 | plan Tasks 6, 7 — enumeration + file bytes |
| `impl-d-identity-measure` | GLM 5.3 | plan Tasks 8, 9 — feed-driven identity + re-baseline |
| `review-a` … `review-d` | Mistral Large 4 | one fresh reviewer per batch (4) |
| final whole-branch review | Mistral Large 4 | reuses the Batch D reviewer's context |

One implementer runs at a time (the skill forbids parallel implementers, and cargo builds
on this machine are CPU-heavy enough that sequential dispatch is also the compute-
friendly choice). Model selection is verified per dispatch: every implementer report
must state the model id it ran as, and a dispatch that fails `config_name` is corrected
before work starts.

## How the routing actually works in Vibe (verified 2026-12-06)

`config_name` on a spawn takes a **subagent type**, not a model alias: the built-ins are
`default` (the session's own model) and `explore` (read-only). Per-subagent models come
from agent profiles — `~/.vibe/agents/NAME.toml` with `agent_type = "subagent"` and
`active_model` set to an alias from `[[models]]` — and **Vibe loads them at startup**:
profiles created mid-session are invisible (`subagent_type_not_found`) until restart.
`active_model` never falls back: an unknown alias rejects the agent file outright.

This project's three profiles live in `~/.vibe/agents/`:

| profile | `active_model` | role |
| --- | --- | --- |
| `impl-glm` | `zai-glm-5-3` | batches A, C, D (integration implementer) |
| `impl-ds` | `deepseek-v4-1-flash-1017` | batch B (transcription implementer) |
| `reviewer-ml` | `mistral-large-4-0` | all task reviews + the final whole-branch review |

`mistral-large-4-0` needed a `[[models]]` entry in `~/.vibe/config.toml` (it was catalog
but not config); it was added 2026-12-06, backup at `~/.vibe/config.toml.pre-sdd`.
