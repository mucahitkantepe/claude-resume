#!/usr/bin/env bash
# Record demo.gif from the made-up sessions in scripts/demo-sessions.py. Your own sessions, index
# and shell configuration are never read: everything lives in target/demo.
set -euo pipefail
cd "$(dirname "$0")/.."

command -v vhs >/dev/null || { echo "record-demo: needs vhs (brew install vhs)" >&2; exit 1; }
cargo build --release --locked
rm -rf target/demo
python3 scripts/demo-sessions.py target/demo/.claude/projects

# The key binding from the README; vhs starts zsh with its own config, never your ~/.zshrc.
cat > target/demo/widget.zsh <<'EOF'
claude-resume-widget() {
  local cmd
  cmd=$(claude-resume --height 50% --print -- ${BUFFER:+"$BUFFER"} </dev/tty)
  if [[ -n $cmd ]]; then
    BUFFER=$cmd
    zle accept-line
  else
    zle reset-prompt
  fi
}
zle -N claude-resume-widget
bindkey '^G' claude-resume-widget
EOF

unset CLAUDE_RESUME_DB CLAUDE_RESUME_NO_SYNC
export CLAUDE_CONFIG_DIR="$PWD/target/demo/.claude"
export PATH="$PWD/target/release:$PATH"
claude-resume sync --quiet
CLAUDE_RESUME_NO_SYNC=1 vhs scripts/record-demo.tape
echo "record-demo: wrote demo.gif"
