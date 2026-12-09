# claude-resume demo. Run scripts/record-demo.sh, which builds the binary, the made-up sessions
# and the key binding this tape expects in target/demo.
Output demo.gif

Set FontSize 15
Set Width 1200
Set Height 700
Set Theme "Catppuccin Mocha"
Set Padding 16
Set TypingSpeed 60ms
Set Shell zsh

Hide
Type "source target/demo/widget.zsh && clear"
Enter
Show

# Launch
Type "claude-resume"
Enter
Sleep 2s

# Browse sessions
Sleep 1s
Down
Sleep 0.3s
Down
Sleep 0.3s
Down
Sleep 0.3s
Down
Sleep 0.3s

# Fuzzy search — misspelled but still finds it
Sleep 0.5s
Type "karabsan"
Sleep 2.5s

# Navigate the match
Sleep 1.5s

# Clear and search again
Ctrl+W
Sleep 0.5s
Type "websocket"
Sleep 2.5s

# Scroll preview
Ctrl+D
Sleep 0.8s
Ctrl+U
Sleep 1s

# Clear and try another
Ctrl+W
Sleep 0.5s
Type "terraform"
Sleep 2s

# Navigate
Down
Sleep 0.4s
Down
Sleep 0.4s
Up
Sleep 1.5s

# Back to the shell
Escape
Sleep 1s

# The key binding: the picker opens below the prompt, prefilled with what was typed
Type "grafana"
Sleep 0.8s
Ctrl+G
Sleep 2.5s
Down
Sleep 0.6s
Up
Sleep 1.5s
Escape
Sleep 1.5s
