@echo off
rem The terminal UI in this terminal. ssh2socks.exe is a GUI program: a shell
rem does not wait for it and keeps reading the keys, a script does wait.
"%~dp0ssh2socks.exe" tui --here %*
