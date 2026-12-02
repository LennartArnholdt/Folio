# Folio

Schneller PDF-Betrachter und -Editor für GNOME, geschrieben in Rust mit
GTK 4 / libadwaita und [MuPDF](https://mupdf.com) als PDF-Engine.

## Funktionen

**Ansehen**
- Tabs für mehrere Dokumente, Öffnen per Dialog, Drag & Drop oder Dateimanager
- Flüssiges Scrollen und Zoomen (Strg+Mausrad, Touchpad-Pinch, Seitenbreite / ganze Seite)
- Seitenleiste mit Miniaturen und Inhaltsverzeichnis
- Volltextsuche mit Treffer-Navigation, Textauswahl und Kopieren
- Links (intern und extern), Tooltips für Notizen
- Dunkle Seitendarstellung (Helligkeit invertiert, Farben bleiben erkennbar)
- Passwortgeschützte PDFs

**Bearbeiten** (Stift-Knopf oder Strg+E)
- Markieren, Unterstreichen, Durchstreichen, Wellenlinie
- Freihand, Rechteck, Ellipse, Linie, Pfeil (Farbe und Stärke einstellbar)
- Grafiktablett/Stylus: im Auswahlmodus schreibt der Stift direkt (Farbe und
  Stärke des Freihand-Werkzeugs); mit gedrückter Stifttaste oder dem
  Radierer-Ende verschwinden berührte Freihand-Striche sofort. Geschriebenes
  und Radiertes bleibt ein Overlay (Strg+Z je Strich) und wird erst beim
  Speichern oder der nächsten anderen Bearbeitung ins PDF übernommen.
- Textfelder und Notizen; Annotationen verschieben, umfärben, kommentieren, löschen
- Bilder / Unterschriften einfügen
- Schwärzen: Inhalte werden wirklich aus der Datei entfernt
- Formulare ausfüllen (Textfelder, Kontrollkästchen, Auswahllisten)
- Seiten drehen, löschen, duplizieren, leere Seite oder anderes PDF einfügen,
  per Drag & Drop umsortieren, als neues PDF exportieren
- Dokumenteigenschaften (Titel, Autor, …) bearbeiten
- Rückgängig / Wiederholen für alle Änderungen
- Speichern (atomar über temporäre Datei), Speichern unter, mit AES-256-Passwort speichern
- Drucken

## Installation

```sh
./install.sh            # baut und installiert nach ~/.local
./install.sh --default  # zusätzlich Standard-App für PDFs
./install.sh --uninstall
```

Benötigt: Rust, `libgtk-4-dev`, `libadwaita-1-dev`, `clang`, `libclang-dev`,
`build-essential`, `pkg-config`.

## Tastenkürzel

| Kürzel | Aktion |
|---|---|
| Strg+O / Strg+S / Strg+Umschalt+S | Öffnen / Speichern / Speichern unter |
| Strg+P | Drucken |
| Strg+W | Tab schließen |
| Strg+F, Enter / Umschalt+Enter | Suchen, nächster / vorheriger Treffer |
| Strg++ / Strg+− / Strg+0 | Zoom / 100 % |
| Strg+1 / Strg+2 | Seitenbreite / ganze Seite |
| F9 | Seitenleiste |
| Strg+E | Werkzeugleiste |
| Strg+Z / Strg+Umschalt+Z | Rückgängig / Wiederholen |
| Strg+C | Ausgewählten Text kopieren |
| Entf | Ausgewählte Annotation löschen |
| Doppelklick | Wort auswählen / Kommentar bearbeiten |
| Mittlere Maustaste ziehen | Ansicht verschieben |

## Architektur

```
src/
  engine.rs   MuPDF-Dokument in eigenem Thread; Befehle rein, Ereignisse raus.
              Render-Aufträge werden dedupliziert, die zuletzt angeforderte Seite
              hat Vorrang. Undo/Redo über Dokument-Schnappschüsse.
  canvas.rs   Scrollbares Widget (gtk::Scrollable), zeichnet per GPU-Snapshot.
  doc.rs      Ein Tab: Layout, Zoom, Textur-Cache (nur sichtbare Seiten),
              Werkzeuge, Textauswahl, Formulare, Suche, Seitenleiste.
  window.rs   Fenster, Kopf-/Werkzeugleiste, Aktionen, Dialoge, Drucken.
  main.rs     App-Start, Tastenkürzel, CSS.
```

MuPDF-Objekte sind nicht threadsicher, daher besitzt jeder Tab einen eigenen
Engine-Thread. Die Oberfläche blockiert nie auf das Rendern: Fehlt eine Seite in
der passenden Auflösung, wird die vorhandene skaliert angezeigt, bis die neue
Textur da ist.

## Tests

```sh
cargo test
```

Die Engine-Tests decken Annotationen, Undo/Redo, Speichern, Formulare,
Seitenoperationen, Suche, Schwärzen, Bilder und Passwortschutz ab.

Für Oberflächentests ohne sichtbares Fenster:

```sh
gtk4-broadwayd :7 &
GDK_BACKEND=broadway BROADWAY_DISPLAY=:7 \
PDFED_SHOT=/tmp/shot.png PDFED_ACTIONS="edit-mode;tool=pen;sim=100,100>200,150" \
  cargo run -- tests/fixtures/sample.pdf
```

`PDFED_ACTIONS` führt Fensteraktionen nacheinander aus (`sim=x,y>x,y` simuliert
Ziehen mit der Maus), `PDFED_SHOT` speichert danach ein Bild des Fensters.

## Lizenz

AGPL-3.0-or-later (wegen MuPDF), siehe [LICENSE](LICENSE).
