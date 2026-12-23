# SpaceScout

Zeigt, was auf deiner Windows-Festplatte wirklich Platz braucht und was davon weg kann.

*Fast, free disk space analyzer for Windows (German UI), written in Rust.*

## Download

**[SpaceScout.exe herunterladen](https://github.com/HW1312/SpaceScout/releases/latest/download/SpaceScout.exe)** und starten, keine Installation nötig.

SpaceScout fragt beim Start nach Administratorrechten. Damit liest es die Dateitabelle des Laufwerks (MFT) direkt und ist viel schneller. Ohne diese Rechte läuft es auch, nur langsamer und ohne Systemordner.

## Was es kann

- **Schneller Scan** ganzer NTFS-Laufwerke; andere Laufwerke und einzelne Ordner werden normal gelesen
- **Ordnerbaum, Treemap, größte Dateien, Dateitypen und Alter** der Dateien
- **Aufräumen**: findet Caches, temporäre Dateien, Build-Ordner und alte Downloads und schätzt ein, wie sicher man sie löschen kann
- **Löschen** in den Papierkorb oder endgültig, immer erst nach Bestätigung. Endgültiges Löschen zeigt Fortschritt und Restzeit und lässt sich abbrechen
- **Live-Aktualisierung**: was du im Explorer löschst oder umbenennst, ändert sich auch hier. Neue Dateien erscheinen nach einem Klick auf ⟳ (oder F5)
- **Ruhezustand** verkleinern oder ausschalten, um den Platz von `hiberfil.sys` zurückzubekommen

## Automatische Updates

SpaceScout sucht beim Start und danach alle vier Stunden nach einem neuen Release auf GitHub, lädt es und prüft die SHA-256-Prüfsumme. Ist noch nichts gescannt, startet es gleich in der neuen Version. Sonst erscheint oben ein Update-Knopf, und spätestens beim Schließen wird das Update installiert.

Mit `SpaceScout.exe --no-update` bleibt die Update-Suche aus.

## Selbst bauen

```powershell
cargo run --release
```

Neues Release: Version in `Cargo.toml` erhöhen, committen, dann `pwsh scripts/release.ps1`.

## Lizenz

[MIT](LICENSE)
