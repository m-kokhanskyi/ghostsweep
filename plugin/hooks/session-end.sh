# Hands the ending session to the ghostsweep program, which reads the hook's
# JSON from stdin. Without the program there is nothing to do.
if command -v ghostsweep >/dev/null 2>&1; then
  exec ghostsweep hook session-end
fi
if [ -x ~/.local/bin/ghostsweep ]; then
  exec ~/.local/bin/ghostsweep hook session-end
fi
if [ -x ~/.cargo/bin/ghostsweep ]; then
  exec ~/.cargo/bin/ghostsweep hook session-end
fi
exit 0
