# Notes for Claude Code

## Graphify first

This project has a local Graphify knowledge graph of the code (`graphify-out/`, not committed: it is listed in `.git/info/exclude`).

- Before searching the code (grep, glob, reading files one by one), ask the graph and then open only the files it points to:
  - `graphify query "<question>"` — relevant symbols with file and line
  - `graphify explain "<Symbol>"` — a symbol and its neighbours
  - `graphify path "<A>" "<B>"` — how two parts connect
  - `graphify-out/GRAPH_REPORT.md` — subsystems and key nodes, for a broad overview
- If `graphify-out/` is missing or stale (after a pull, a branch switch or your own commits), rebuild it offline, code only:
  `env -u GEMINI_API_KEY -u GOOGLE_API_KEY graphify update .`
  (first build: `graphify extract . --code-only` then `graphify cluster-only . --no-label`, with the same env).
- Never run graphify without `--code-only` or with API keys in the environment: the semantic pass would send files to an external API.
- Do not commit `graphify-out/`.

## graphify

This project has a knowledge graph at graphify-out/ with god nodes, community structure, and cross-file relationships.

Rules:
- When graphify-out/graph.json exists, use the graph before your first grep, search or source-file read for a codebase question, and put this rule in every subagent prompt that explores code. For a precise structural lookup, run a terse `file:line` command — `graphify def NAME`, `graphify callers NAME` / `graphify callees NAME` (add `--depth 3` for callers of callers), `graphify chain FROM TO`, `graphify importers FILE`, `graphify tests NAME`, or `graphify outline FILE`; `callers` already cross-checks with rg, so do not grep again to confirm. Use `graphify query "<question>"` for a broad question about how a feature spans files. Read raw files only for the lines these commands point to. Use `graphify path "<A>" "<B>"` for relationships and `graphify explain "<concept>"` for focused concepts. When the answer is under a Markdown heading, `graphify section "<heading>"` prints that section's text, so the .md need not be opened. These return a scoped subgraph, usually much smaller than GRAPH_REPORT.md or raw grep output.
- If graphify-out/wiki/index.md exists, use it for broad navigation instead of raw source browsing.
- Read graphify-out/GRAPH_REPORT.md only for broad architecture review or when query/path/explain do not surface enough context.
- After modifying code, run `graphify update .` to keep the graph current (AST-only, no API cost).
- A committed graphify-out/graph.json is rewritten whole on every build, so a large diff to it in a pull request is expected. Do not flag it as churn or suggest skipping the graph rebuild or its hooks.
