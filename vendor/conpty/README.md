# Windows ConPTY side-load

Place `conpty.dll` and `OpenConsole.exe` (Windows Terminal / WezTerm OpenConsole)
here to enable `PSEUDOCONSOLE_PASSTHROUGH_MODE` (kitty APC graphics) on Windows.

`build.rs` copies both files next to the built `termrs.exe` (same directory)
from, in order:

1. `TERMRS_CONPTY_DIR`
2. `vendor/conpty/`
3. `%USERPROFILE%\.cargo\bin`

Missing files are skipped; termrs then uses the system conhost (iTerm2 OSC 1337
images still work, kitty APC may be swallowed by ConPTY).
