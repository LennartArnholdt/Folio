#!/bin/sh
# Folio bauen und für den aktuellen Benutzer installieren.
#   ./install.sh            installieren
#   ./install.sh --default  zusätzlich als Standard-App für PDFs setzen
#   ./install.sh --uninstall
set -e
cd "$(dirname "$0")"

APP_ID=de.arnholdt.PdfEditor
BIN="$HOME/.local/bin/folio"
APPS="$HOME/.local/share/applications"
ICONS="$HOME/.local/share/icons/hicolor"

if [ "$1" = "--uninstall" ]; then
    rm -f "$BIN" "$APPS/$APP_ID.desktop" "$ICONS/scalable/apps/$APP_ID.svg"
    update-desktop-database "$APPS" 2>/dev/null || true
    echo "Folio entfernt."
    exit 0
fi

cargo build --release
install -Dm755 "${CARGO_TARGET_DIR:-target}/release/folio" "$BIN"
install -Dm644 data/$APP_ID.svg "$ICONS/scalable/apps/$APP_ID.svg"
# absoluter Pfad, falls ~/.local/bin nicht im PATH der Sitzung liegt
sed "s|^Exec=folio|Exec=$BIN|" data/$APP_ID.desktop > "$APPS/$APP_ID.desktop"
update-desktop-database "$APPS" 2>/dev/null || true
gtk-update-icon-cache -f -t "$ICONS" 2>/dev/null || true

if [ "$1" = "--default" ]; then
    xdg-mime default $APP_ID.desktop application/pdf
    echo "Folio ist jetzt Standard für PDFs."
fi
echo "Installiert: $BIN"
