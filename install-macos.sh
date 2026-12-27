#!/bin/sh
# DeskHand macOS installer: copies the binary, registers a LaunchAgent so it
# starts at login, and starts it now. Run with --uninstall to remove.
set -e
INSTALL_DIR="$HOME/.local/bin"
DATA_DIR="$HOME/Library/Application Support/DeskHand"
PLIST="$HOME/Library/LaunchAgents/com.deskhand.agent.plist"
if [ "$1" = "--uninstall" ]; then
  launchctl unload "$PLIST" 2>/dev/null || true
  rm -f "$PLIST" "$INSTALL_DIR/deskhand"
  echo "DeskHand uninstalled. Data folder kept: $DATA_DIR"
  exit 0
fi
SRC="$(dirname "$0")/deskhand"
[ -f "$SRC" ] || { echo "deskhand binary not found next to install-macos.sh"; exit 1; }
mkdir -p "$INSTALL_DIR" "$HOME/Library/LaunchAgents" "$DATA_DIR"
cp "$SRC" "$INSTALL_DIR/deskhand"
chmod +x "$INSTALL_DIR/deskhand"
cat > "$PLIST" <<PLISTEOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.deskhand.agent</string>
  <key>ProgramArguments</key>
  <array><string>$INSTALL_DIR/deskhand</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict>
</plist>
PLISTEOF
launchctl unload "$PLIST" 2>/dev/null || true
launchctl load "$PLIST"
sleep 2
echo "DeskHand installed and running."
cat "$DATA_DIR/ready.txt" 2>/dev/null || true
echo "Grant Accessibility and Screen Recording permission to deskhand in"
echo "System Settings > Privacy & Security, or clicks/screenshots will fail."
