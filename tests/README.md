# tests

What the build workflow (`.github/workflows/build.yml`) runs against the packaged shill, besides its unit tests:

| | what | gate |
|---|---|---|
| `conformance/` | 108 cases agents rely on from a Bash on Windows (arguments to native programs, paths, encoding, line endings, processes, limits, `#!` scripts, tools, errors), run through `bash.exe -c` and through the MCP server (`bash.exe --mcp`) | every case passes, both ways |
| `compat/` | brush's compat suite (`third_party/brush/brush-shell/tests/cases/compat`) run directly on packaged `dist/shill/bash.exe` in Windows Job Objects (no Git Bash/MSYS2) against recorded GNU Bash 5.3 golden expectations (`compat/bash-5.3-golden.json`) | no failure or hang beyond `compat/baseline-windows.txt`, and at least its count of passing cases |

Refresh `compat/bash-5.3-golden.json` whenever compat YAML cases change via `scripts/refresh-bash-golden.sh` (uses local WSL Bash 5.3 or Docker `bash:5.3`).

`echoargs/` builds the helper that shows what a native program received.
