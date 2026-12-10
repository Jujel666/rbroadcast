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
