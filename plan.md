# Plan: Vollstaendiges Desktop-Backup mit granularem Restore

## Ziel

Boxup soll ein vollstaendiges, alltagstaugliches Backup-System werden. Neben
ganzen Snapshots sollen einzelne Dinge gezielt und sicher zurueckgeholt werden:

- einzelne Dateien und Ordner, auch direkt an den Originalort;
- logische Einheiten wie ein Omarchy-Plugin, ein Theme, die Hyprland-Konfiguration,
  eine App-Konfiguration oder Dotfiles;
- auf einem frisch installierten System eine Auswahl dieser Einheiten samt
  Paketliste.

Jeder Restore in den Originalort muss sich rueckgaengig machen lassen. Das
bestehende Sicherheitsmodell (AGENTS.md, docs/RESTORE.md) bleibt unveraendert
gueltig und wird nicht fuer Komfort aufgeweicht.

Dieser Plan ersetzt den frueheren TUI-Ausbauplan. Die TUI ist im aktuellen
Arbeitsstand entfernt; die Desktop-Oberflaeche ist das Omarchy-Plugin
`xclipsen.boxup` (Repository `boxup-quickshell`) ueber `boxup ui`,
`boxup-session` und `boxup-remote`.

## Gesamtstand (2026-10-24, Branch `restore-items`, Commit `eca1a66`)

Phasen 0 und 1 sind umgesetzt, Phasen 2 bis 5 im Core weitgehend; offen sind vor
allem die Plugin-Oberflaeche (Repository `boxup-quickshell`), einzelne
Komfortfunktionen und Phase 6. `cargo test --locked`: 279 Tests gruen. Der Stand
je Phase steht jeweils im Abschnitt "Stand". Die Nutzerdoku liegt in README.md,
docs/RESTORE.md, docs/QUICKSHELL.md und docs/PROTOCOL.md.

Entscheidung des Nutzers: Restores sollen nie nach einem Passwort fragen. Umgesetzt
ist das fuer alles im eigenen Home ueber den Session-Broker `boxup-session`
(Polkit `org.boxup.session-broker`, `allow_active=yes`): nur eigene Dateien,
setuid/setgid-Bits und File-Capabilities werden entfernt, fremde Gruppen auf den
Aufrufer abgebildet. Systempfade, Dateien anderer Benutzer, Home-Remapping und das
Abschalten der Automatik brauchen weiterhin den Admin-Broker `boxup-remote`
(`auth_admin`).

## Ausgangslage (Arbeitsstand vor dem Umbau, 2026-10-24)

Vorhanden und getestet (`cargo test`: 141 Tests gruen):

- Backup mit Phasen, Fortschritt, Lock-Warteschlange, due/calendar-Timern;
- Docker-, PostgreSQL- und systemd-Quiescing mit Recovery-Journal;
- Index v5 mit deduplizierten Pfaden und Metadaten, FTS5-Suche, Offline-Compact;
- versioniertes JSON-UI-Protokoll (`hello`, `status`, `snapshots`, `browse`,
  `backup_start`, `index_refresh_start`, `automation_set`, `restore_copy`,
  `restore_replace`) und der Broker `boxup-remote` fuer lokal (Polkit) und SSH;
- Restore in ein neues Ziel mit Live-Manifest, Archiv-ID-Revalidierung und
  `RENAME_NOREPLACE`; Originalpfad-Restore mit `RENAME_EXCHANGE`; Root-Merge
  als Notfallmodus.

Luecken, die das Ziel blockieren:

1. Ordner koennen nicht an den Originalort zurueck. `restore_replace` akzeptiert
   nur eine existierende regulaere Datei (`src/bin/boxup-remote.rs:258-266`).
2. `restore_original_root` behaelt keine Rollback-Kopie: der ausgetauschte
   aktuelle Inhalt landet im Staging und wird geloescht
   (`src/restore.rs:251-363`). Nur der Broker legt vorher eine rsync-Kopie an.
3. Es gibt keine Restore-Historie und kein Undo. Restores werden nicht als Job
   erfasst; `before-replace-*` wird nie wieder angeboten.
4. Es gibt keine logischen Einheiten. Ein Omarchy-Plugin besteht aus
   `~/.config/omarchy/plugins/ID/` und seinem Eintrag in
   `~/.config/omarchy/shell.json`. `shell.json` kann nur als ganze Datei
   ersetzt werden und wuerde dabei andere Plugin- und Bar-Einstellungen
   ueberschreiben.
5. Fuer CLI-Benutzer ohne Root gibt es keinen sicheren Kopie-Restore.
   `boxup-root restore-safe` und `restore-original` haben seit dem Entfernen der
   TUI keinen Aufrufer mehr. Der normale `boxup restore` verlangt Staging auf
   dem Ziel-Dateisystem; auf diesem Rechner ist `/home` ein eigenes
   Btrfs-Subvolume (`@home`), daher scheitert `--to /home/...` mit einem
   System-Profil.
6. Es gibt keine Versionsliste einer Datei, keine Vorschau, keinen Vergleich mit
   dem aktuellen Stand und keine Suche im UI-Protokoll.
7. Das Inventar enthaelt keine Paketlisten und kein Dateisystem-Layout. Ein neues
   System kann daher nicht aus dem Backup heraus geplant werden.
8. Seit `boxup-notify@.service` entfernt wurde, gibt es auf dem Desktop keine
   aktive Fehlermeldung mehr. Es bleibt nur der Discord-Webhook.

Bei der Analyse gefundene Fehler (Phase 0):

- `restore_overwrite_root` prueft geschuetzte Ziele nicht mit
  `ensure_not_denied(.., false)`, anders als `restore_original_root`
  (`src/restore.rs:212` gegenueber `:268`). Ein archiviertes
  `STATE/inventory/...` koennte so per Root-Merge in den live State-Ordner
  geschrieben werden.
- `restore_replace` prueft nur den Typ des aktuellen Ziels, nicht den des
  archivierten Eintrags. Ein archivierter Ordner koennte eine Datei ersetzen.

## Leitlinien

- Der SQLite-Index bleibt ein unvertrauenswuerdiger Browse-Cache. Entdeckung
  und Anzeige duerfen ihn nutzen; jeder Restore wird live validiert.
- Muster (Globs) dienen nur der Entdeckung. Ein Restore-Plan enthaelt
  ausschliesslich literale, normalisierte Archivpfade und durchlaeuft dieselben
  Pruefungen wie heute.
- Jede Ersetzung am Originalort behaelt den vorherigen Zustand als Rollback.
- Root fuehrt nur feste Operationen aus. Desktop-Aktionen wie
  `omarchy plugin enable` laufen im Benutzerkontext des Plugins, nie als Root.
- Shellfreie Ausfuehrung, keine Secrets in argv, Logs oder UI-Ausgaben.
- Wiederherstellen ist keine Initialisierung: kein `init`, kein Timer und keine
  Credential-Aenderung als Nebeneffekt.

## Kernkonzept: Restore-Items

Ein Restore-Item ist eine benannte Gruppe literaler Archivpfade plus optionaler,
typisierter Folgeaktionen. Ein einzelner Ordner ist das einfachste Item.

```toml
# /usr/share/boxup/items.d/omarchy.toml (unveraenderlich, aus dem Paket)
[[item]]
kind = "omarchy-plugin"
label = "Omarchy-Plugin"
discover = "home/*/.config/omarchy/plugins/*"   # nur Entdeckung im Index
paths = ["{match}"]
post_actions = [
  { type = "omarchy-plugin-enable", from = "home/{user}/.config/omarchy/shell.json" },
]
```

Ablauf:

1. Entdeckung: `ui items{snapshot}` listet aus dem Index gefundene Items mit
   Typ, Label, Pfaden, Groesse und Hinweis auf den Cache-Status.
2. Planung: Der Broker loest das gewaehlte Item gegen das Live-Manifest auf und
   meldet je Pfad: neu, ersetzt, unveraendert, Symlink oder fehlendes Linkziel.
3. Ausfuehrung: Alle Pfade werden gemeinsam gestaged und verifiziert, dann
   nacheinander mit Rollback publiziert (siehe Phase 1).
4. Folgeaktionen: Der Broker liefert sie nur als typisierte Vorschlaege. Das
   Omarchy-Plugin fuehrt sie nach Bestaetigung als Benutzer mit fester argv aus.

Omarchy-Plugin konkret:

- Pfad: `home/USER/.config/omarchy/plugins/ID/` inklusive `.git`, falls
  vorhanden.
- Aktivierung: Der Broker liest das archivierte `shell.json` begrenzt
  (z. B. 256 KiB), parst es als JSON und extrahiert nur `plugins[].id` und die
  Bar-Platzierung des Plugins. Daraus entsteht der Vorschlag
  `omarchy plugin enable ID PLACEMENT`. `shell.json` selbst wird nicht ersetzt.
- Symlink-Plugins wie `superwhisper-panel -> /opt/...` enthalten im Archiv nur
  den Link. Fehlt das Linkziel, meldet der Plan "Paket installieren" statt
  einen toten Link stillschweigend wiederherzustellen.
- Plugin-eigene Konfiguration (z. B. `~/.config/boxup-shell` fuer
  `xclipsen.boxup`) wird nur ueber explizite Katalogeintraege verknuepft, nicht
  geraten.

Geplante Item-Typen:

| Typ | Pfade | Folgeaktion |
|---|---|---|
| `path` | beliebige Datei oder Ordner | keine |
| `omarchy-plugin` | `~/.config/omarchy/plugins/ID` | `omarchy plugin enable` |
| `omarchy-theme` | `~/.config/omarchy/themes/NAME` | optional `omarchy theme set` |
| `omarchy-config` | `hypr`, `omarchy/hooks`, `omarchy/extensions`, Bar-Layout | `hyprctl reload` |
| `app-config` | `~/.config/APP`, `~/.local/share/APP` aus dem Katalog | Warnung, wenn App laeuft |
| `dotfiles` | `.bashrc`, `.gitconfig`, `.ssh`, `.gnupg` (strenge Modi) | keine |
| `browser-profile` | Firefox/Chromium-Profil | App muss geschlossen sein |
| `system-packages` | Inventar-Paketliste | Diff und Skriptdatei, nie Auto-Install |
| `docker-volume` | Docker-Staging laut Inventar | Hinweis auf Stop/Start |
| `custom` | eigene Definition in `~/.config/boxup/items.toml` | keine |

Eigene Item-Definitionen sind unvertrauenswuerdig, aber ungefaehrlich: Sie
erzeugen nur Pfadlisten, die dieselbe Validierung durchlaufen wie jede
manuelle Auswahl.

## Phase 0: Arbeitsstand konsolidieren

1. Den grossen uncommitteten Umbau (TUI-Entfernung, UI-Protokoll und Broker,
   Index v5, Packaging) nach Review in logische Commits aufteilen.
2. Die beiden Analysefehler beheben und mit Tests absichern:
   Denied-Pruefung im Root-Merge und archivierter Typ bei `restore_replace`.
3. CLI-Restore fuer Desktop-Benutzer: `boxup restore SNAP PATH` mit
   installiertem System-Profil delegiert an den Broker und publiziert wie das
   Plugin unter `~/Restored/Boxup/HOST/`. `--to` nutzt Fallback-Staging auf dem
   Ziel-Dateisystem, damit Ziele unter `/home` funktionieren.
4. `boxup-root restore-safe` und `restore-original` entweder neu anbinden oder
   entfernen; keine toten privilegierten Einstiegspunkte.
5. End-to-End-Tests fuer `boxup-remote` mit Fake-Borg: Anfragegrenzen,
   `restore_copy`, `restore_replace`, Fehlercodes, Journal-Eintraege.
6. README, docs/RESTORE.md und docs/QUICKSHELL.md auf den neuen Stand bringen.

Abnahme: `cargo test` gruen, `scripts/verify-*.sh` gruen, keine privilegierte
Operation ohne Aufrufer und Test.

### Stand

Erledigt:

- 1: Der Umbau ist in logische Commits aufgeteilt (`4a6adcf` bis `eca1a66`).
- 2: Der Root-Merge prueft geschuetzte Ziele mit `ensure_not_denied(.., false)`.
  Der Typ-Fehler von `restore_replace` ist durch die neue In-place-Engine
  ueberholt: Typwechsel sind jetzt bewusst erlaubt, weil die vorige Version
  erhalten bleibt (siehe Phase 1).
- 3: `boxup restore SNAP PATH` ohne `--to` publiziert eine Kopie unter
  `~/Restored/Boxup/HOST/`, mit System-Profil ueber den Session-Broker (Pfade im
  Home) oder den Admin-Broker. `--to` nutzt Fallback-Staging
  `.boxup-restore/HOST` auf dem Ziel-Dateisystem.
- 4: `restore-safe` und `restore-original` sind entfernt; in den Live-Zustand
  schreibt `boxup-root` nur noch mit dem Notfall-Merge `restore-overwrite`.
- 5: Die Broker-Logik (`src/broker/`) ist mit Fake-Backend getestet:
  Anfragegrenzen, Kopie, Ersetzen, Historie, Scopes, Fehlercodes und redigierte
  Journal-Diagnose. Reale Borg-Tests: `tests/cli_restore.rs`,
  `tests/inplace_restore.rs`.
- 6: README und docs sind auf dem neuen Stand.

Offen:

- Die Binaries `boxup-remote` und `boxup-session` selbst (pkexec-UID,
  Profilpruefung, stdin/stdout) haben keine eigenen End-to-End-Tests.
- `scripts/verify-*.sh` wurden fuer diesen Stand nicht erneut geprueft.

## Phase 1: Ordner-Restore am Originalort mit Undo

### 1. Rollback statt Loeschen

- Beim `RENAME_EXCHANGE` wird der ausgetauschte aktuelle Baum nicht mehr im
  Staging geloescht, sondern auf demselben Dateisystem atomar in einen
  Rollback-Bereich verschoben:
  - unter dem Restore-Home: `~/Restored/Boxup/HOST/before-RESTORE_ID/PFAD`;
  - sonst (nur Admin): root-only `before-RESTORE_ID/` im Restore-Staging des
    Ziel-Dateisystems, also `/var/lib/boxup-restore/HOST` oder
    `.boxup-restore/HOST` an der Dateisystem-Wurzel.
- Kein zusaetzlicher rsync-Kopierlauf, kein doppelter Platzbedarf, exakte
  Metadaten.

### 2. Restore-Journal und Historie

- Vor der ersten Publikation schreibt Boxup
  `STATE/restores/RESTORE_ID.json`: Archiv, Archiv-ID, Pfade, Ziele,
  Rollback-Orte und Zustand je Pfad.
- Restores werden als Jobart `restore` in der Job-Historie gefuehrt.
- Neue UI-Aktionen: `restores` (Liste mit Groesse und Undo-Verfuegbarkeit),
  `restore_undo{id}` und `restore_discard{id}`.
- Undo ist selbst ein Exchange mit Rollback, also wieder rueckgaengig machbar.

### 3. Ordner und Mehrpfad-Items

- `restore_replace` akzeptiert existierende Ordner, Dateien, Symlinks und
  fehlende Ziele. Typwechsel (Datei, Ordner, Symlink) sind erlaubt: die vorige
  Version bleibt erhalten und Undo tauscht sie zurueck. Symlinks werden als Links
  ersetzt und nie verfolgt; Symlink-Eltern bleiben verboten.
- Mehrpfad-Items: zuerst alles stagen und verifizieren, dann publizieren. Bei
  einem Fehler werden bereits publizierte Pfade aus dem Rollback
  zurueckgetauscht. Nach einem Absturz meldet der naechste Broker-Aufruf das
  offene Journal und bietet Abschliessen oder Undo an.
- Eigentuemer unter dem Restore-Home: Archiv-UID/GID des Home-Besitzers werden
  auf den aktuellen Besitzer abgebildet, Modi bleiben exakt (z. B. 0600 fuer
  SSH-Schluessel). Eintraege fremder UIDs im Home werden gemeldet statt
  stillschweigend umgeschrieben.

Abnahme:

- Ein Ordner unter `~/.config` laesst sich ersetzen, rueckgaengig machen und
  erneut herstellen; Inhalt, Modi und Symlinks stimmen danach exakt.
- Ein Fehler im zweiten Pfad eines Items hinterlaesst den Ausgangszustand.
- Ein simulierter Abbruch nach der ersten Publikation wird beim naechsten Aufruf
  erkannt.

### Stand

Erledigt (`src/restore/replace.rs`, `src/restore/journal.rs`):

- Austausch per `renameat2(RENAME_EXCHANGE)` bzw. `RENAME_NOREPLACE`; die vorige
  Version wird per Rename behalten, nie automatisch geloescht. Root-only
  Rollback-Orte heissen `before-ID` (nicht `rollback-ID`).
- Journal `STATE/restores/ID.json` mit Zustaenden `prepared`, `publishing`,
  `applied`, `undone`, `partial`, `failed`, `discarded`; Journal-Lock.
- UI-Aktionen `restore_plan`, `restore_replace`, `restores`, `restore_undo`,
  `restore_redo`, `restore_discard`; CLI `boxup restore --in-place [--yes]` und
  `boxup restores [undo|redo|discard ID]`.
- Mehrpfad-Restores: erst alles stagen und pruefen, bei Fehler automatisch
  zuruecktauschen. Nach einem Absturz gleicht der naechste Journal-Zugriff ab
  (`prepared` wird `failed`, `publishing` wird `partial` oder `failed`);
  `partial` laesst sich rueckgaengig machen oder verwerfen.
- Eigentuemer: Admin-Restores behalten die archivierten Metadaten exakt.
  Session-Restores akzeptieren nur eigene Dateien (fremde UIDs werden vor dem
  Extrahieren abgelehnt), bilden fremde Gruppen auf den Aufrufer ab und
  entfernen setuid/setgid und File-Capabilities. UID-Abbildung eines anderen
  Homes gibt es nur ueber Home-Remapping (Phase 5).
- Die Abnahme ist durch Tests in `src/restore/replace/tests.rs` und
  `tests/inplace_restore.rs` (reales Borg) abgedeckt.

Offen:

- Restores erscheinen nicht als Jobart `restore` in der Job-Historie bzw. in
  `status`; die Historie steht nur im Journal (`boxup restores`).
- "Abschliessen" eines `partial`-Restores gibt es nicht; fehlende Pfade brauchen
  einen neuen Restore.
- Typwechsel sind erlaubt, haben aber noch keinen eigenen Test.
- `boxup doctor` meldet nur noch nicht abgeglichene Records (`prepared`,
  `publishing`); bereits abgeglichene `partial`-Restores gelten als in Ordnung,
  obwohl ihre Ziele gemischt sein koennen.

## Phase 2: Item-Katalog und Omarchy

1. Modul `src/items.rs`: Katalog laden (eingebaut plus
   `/usr/share/boxup/items.d/*.toml`, optional Benutzerdatei), Entdeckung gegen
   den Index, Aufloesung gegen das Live-Manifest.
2. UI-Aktionen `items{snapshot}`, `item_plan{snapshot,item}` und
   `item_restore{snapshot,item,confirmation}`.
3. Omarchy-Items: Plugins, Themes, Hyprland, Hooks, Menu-Extensions,
   Bar-Layout. Folgeaktionen als typisierte Vorschlaege.
4. App-Katalog fuer verbreitete Programme (Terminal-Emulatoren, Neovim,
   VS Code, Browser, Spiele-Saves). Laufende Programme werden ueber `/proc`
   erkannt und gemeldet.
5. Plugin-Oberflaeche: Ansicht "Wiederherstellen" mit Item-Liste je Snapshot,
   Plan-Review (neu/ersetzt/unveraendert), Ausfuehrung, Folgeaktionen und
   Restore-Historie mit Undo.

Abnahme:

- Ein geloeschtes Omarchy-Plugin erscheint als Item, wird wiederhergestellt und
  nach Bestaetigung mit seiner frueheren Platzierung aktiviert.
- `shell.json` wird dabei nicht ersetzt; andere Plugins bleiben unberuehrt.
- Ein Symlink-Plugin mit fehlendem Linkziel wird klar gemeldet.

### Stand

Erledigt (`src/items/`):

- Eingebauter Katalog im Code plus Benutzerdatei `~/.config/boxup/items.toml`
  (Pfade relativ zum Home, nur literal, keine Folgeaktionen). Entdeckung nur aus
  dem Index, Aufloesung live; geschuetzte Pfade werden mit Hinweis
  uebersprungen.
- Item-Arten im Code: `path`, `omarchy_plugin`, `omarchy_theme`,
  `omarchy_config` (`omarchy:hyprland|shell|hooks|extensions|branding|themed|backgrounds`),
  `app` (24 Programme, darunter Terminals, Editoren, Shells, Browser, `ssh`,
  `gnupg`) und `custom`. `dotfiles` und `browser-profile` sind als `app:`-Eintraege
  umgesetzt, `system-packages` als `boxup packages diff` (Phase 5).
- UI-Aktionen `items`, `item_plan`, `item_restore` in beiden Brokern; CLI
  `boxup items list|plan|restore` und `boxup ui items`. Fehlercodes
  `apps_running` und `not_in_snapshot`.
- Omarchy-Plugins: Link-Ziele im Home werden mit restauriert, Ziele ausserhalb
  nur gemeldet; Aktivierung mit frueherer Bar-Position als Vorschlag aus dem
  archivierten `shell.json` (max. 256 KiB); Install-Skript des Git-Repositorys
  als Vorschlag. Laufende Programme werden ueber `/proc` erkannt (nur Prozesse
  des gebundenen Benutzers).
- Folgeaktionen sind nur Vorschlaege mit fester argv; die CLI fragt auf einem
  Terminal je Aktion einzeln und fuehrt sie als Benutzer ohne Shell aus.
- Die Abnahme ist durch Tests in `src/items/tests.rs` abgedeckt.

Offen:

- Katalogdateien unter `/usr/share/boxup/items.d/*.toml`.
- Item-Art `docker-volume` und Spiele-Saves im App-Katalog.
- Punkt 5, die Ansicht "Wiederherstellen" im Plugin (Repository
  `boxup-quickshell`); die Regeln dafuer stehen in docs/QUICKSHELL.md.

## Phase 3: Finden, Versionen, Vorschau

1. `ui search{query,all_snapshots,offset,limit}` mit Paging (heute nur CLI,
   max. 1000 Treffer).
2. `ui versions{path}`: unterschiedliche Versionen eines Pfads ueber alle
   Snapshots aus `file_versions` (Index v5) mit erstem und letztem Snapshot.
   Fallback-Abfrage fuer v3/v4.
3. "Neueste Version vor Zeitpunkt X" als Restore-Ziel.
4. Vorschau ueber den Broker: begrenzte Textvorschau (`borg extract --stdout`,
   z. B. 256 KiB, Steuerzeichen entfernt), Binaerdateien nur mit Metadaten.
   Standardmaessig nur fuer Pfade unter dem Restore-Home.
5. Vergleich mit dem aktuellen Stand: Groesse, mtime, Modus; Text-Diff fuer
   kleine Dateien.
6. "Geloeschte Dateien": `ui browse` mit Live-Abgleich zeigt fuer einen Ordner,
   welche archivierten Eintraege lokal fehlen oder abweichen. Das laeuft als
   Benutzer, ohne Borg, nur `lstat`.
7. Snapshot-Diff im Plugin ueber den Broker (`borg diff`, begrenzt und
   gestreamt).

### Stand

Erledigt:

- 1: `search` mit Paging (Limit 1-500, Anfrage max. 1 KiB, Zaehlung ab 10000
  Treffern als Untergrenze `total_capped`), als Broker-Aktion, `boxup ui search`
  und weiterhin `boxup search`.
- 2: `versions` aus dem Index fuer v3, v4 und v5, mit `deleted_after`; als
  Broker-Aktion, `boxup ui versions` und `boxup versions PATH`.
- 4: `preview` ueber den Broker: live validiert, max. 256 KiB, Text nur bei
  gueltigem UTF-8 ohne NUL, sonst `binary`; Session nur fuer eigene Dateien im
  Home. Steuerzeichen entfernt der Broker nicht, das muss der Client tun.
- 5 und 6: Metadaten-Vergleich `browse` mit `compare: true` (`same`, `changed`,
  `missing`, `type_changed`, `unknown`, `out_of_scope`), ohne Borg, nur `lstat`
  ohne Symlinks zu folgen; CLI `boxup ui browse --compare`.

Offen:

- 3: "Neueste Version vor Zeitpunkt X" als Restore-Ziel.
- 5: Text-Diff fuer kleine Dateien.
- 7: Snapshot-Diff ueber den Broker (heute nur CLI `boxup diff`).

## Phase 4: Verlaesslichkeit und Betrieb

1. Inventar erweitern (wird mitarchiviert):
   - `pacman -Qqen` und `-Qqem`, Flatpak-Apps;
   - Omarchy-Version, Kanal und aktives Theme;
   - Dateisystem-Layout (`findmnt`, Btrfs-Subvolumes).
2. `boxup audit sources`: vergleicht Mounts und Subvolumes unter den Quellen mit
   `one_file_system`. Auf diesem Rechner wuerden z. B. `@log` (`/var/log`) und
   `@pkg` (`/var/cache/pacman/pkg`) als "nicht gesichert, bewusst?" gemeldet,
   ebenso fehlende Quellen.
3. Automatische Restore-Probe `boxup rehearse`: Stichprobe aus dem neuesten
   Archiv in Staging extrahieren, gegen das Manifest pruefen und bei
   unveraenderter Groesse und mtime gegen die Live-Datei hashen. Das Ergebnis
   erscheint in `status`. Optionaler Timer, standardmaessig aus.
4. `boxup doctor`: gesammelte Lesepruefung aus Timer-Zustand, Alter des letzten
   Erfolgs, letztem Check, letzter Probe, Index-Frische, Credential-Modi,
   Known-Hosts-Pinning, Quellen-Audit und Alter des Recovery-Bundles.
5. Benachrichtigungen:
   - Plugin: Bar-Icon zeigt "ueberfaellig/fehlgeschlagen", `notify-send` im
     Benutzerkontext;
   - Core: generischer Webhook (ntfy, Gotify) neben Discord, URL nur aus einer
     root-only Datei;
   - Dead-Man's-Switch (z. B. healthchecks.io-Ping nach Erfolg), weil ein toter
     Rechner selbst nichts melden kann.

### Stand

Erledigt:

- 1: Inventar je Backup mit os-release, Kernel, expliziten und fremden Paketen
  (pacman oder apt-mark), Flatpak-Apps, Omarchy-Version und -Theme des
  Desktop-Benutzers sowie Mount-Layout inklusive Btrfs-Subvolumes. Fehler werden
  zu `null` plus Hinweis und lassen kein Backup scheitern.
- 2: `boxup audit sources [--json]`.
- 3: `boxup rehearse [--sample N] [--max-bytes B] [--json]`; Ergebnis als Job
  `rehearsal` in `status`; `boxup-rehearse@.timer` (woechentlich) wird
  deaktiviert installiert und nie von `boxup automation enable` aktiviert.
- 4: `boxup doctor [--json]` mit Timer, Backup-Alter und Fehlern, Check, Probe,
  Index-Frische, unterbrochenen Restores, Recovery-Bundle, Quellen-Audit,
  Credential-Modi und Known-Hosts-Pinning; ohne Repository-Zugriff.
- 5 (Core): `notifications.webhook_file` (generisches JSON, Fehler bzw. mit
  `notify_success` auch Erfolge), `notifications.healthcheck_file`
  (Ping nach jedem Backup, `/fail` bei Fehler) neben Discord. URLs nur aus
  root-only Dateien, an curl nur ueber eine private Konfigurationsdatei.

Offen:

- 1: Der Omarchy-Kanal wird nicht inventarisiert.
- 5 (Plugin): Bar-Icon "ueberfaellig/fehlgeschlagen" und `notify-send` im
  Repository `boxup-quickshell`.
- `setup-profile` installiert keine Endpoint-Dateien und lehnt Profile mit
  aktivierten Benachrichtigungen ab; die Meldung nennt nur Discord.

## Phase 5: Neuinstallation und Disaster Recovery

1. `boxup recovery bundle create|verify` mit Age:
   - Inhalt: Profil, Passphrase, Routine- und optional Maintenance-Key,
     `known_hosts`, Repokey-Export, Layout-Inventar, Boxup-Version;
   - Empfaenger nur aus Dateien, mindestens zwei;
   - SHA-256 wird im State vermerkt;
   - `verify` entschluesselt mit einer angegebenen Identitaet in ein privates
     Verzeichnis auf Platte, prueft den Inhalt und raeumt auf.
   - Keine Secrets auf stdout oder in argv.
2. Neuinstallations-Assistent im Plugin, nur fuer "selektive Wiederherstellung":
   - Profil ueber `setup-profile` einspielen;
   - `snapshots --live` und Index-Refresh;
   - Item-Checkliste waehlen (Plugins, Themes, Hyprland, Apps, Dokumente, Pakete);
   - Items einzeln mit Undo wiederherstellen.

   Kein `init`, keine Timer. Die Uebernahme als neuer Writer bleibt ein
   bewusster CLI-Ablauf laut docs/ADOPTION.md.
3. Home-Remapping: `home/ALT/...` wird auf das konfigurierte Restore-Home
   abgebildet, mit Besitzer-Mapping. Nur fuer Pfade unter dem archivierten Home,
   nie fuer Systempfade.
4. Paket-Restore: Boxup schreibt eine Diff-Liste und eine Skriptdatei nach
   `~/Restored/Boxup/HOST/` (Repo- und AUR-Pakete getrennt). Der Benutzer fuehrt
   sie selbst aus; Boxup installiert nichts.

### Stand

Erledigt:

- 1: `boxup recovery bundle create|verify|status` mit `age` und `tar`: Profil,
  Passphrase, Routine- und optional Maintenance-Key, `known_hosts`, frischer
  Repokey-Export, neuestes Inventar und Manifest mit SHA-256 je Datei sowie
  Boxup-Version. Mindestens zwei oeffentliche Empfaenger aus Dateien; Hash in
  `STATE/recovery-bundle.json`; `verify` funktioniert ohne Profil und loescht
  sein Arbeitsverzeichnis. System-Profile laufen ueber `boxup-root`.
- 3: Home-Remapping `from_home` (`home/NAME`, `var/home/NAME`, `root`) fuer
  In-place-Restores, nur Admin; CLI `boxup restore ... --in-place --from-home
  home/ALT`. Eintraege anderer Eigentuemer oder Gruppen werden abgelehnt,
  setuid/setgid und File-Capabilities nicht uebernommen.
- 4: `boxup packages diff SNAPSHOT [--json] [--write]`; `--write` legt
  `~/Restored/Boxup/HOST/packages-SNAPSHOT.sh` (0600, nie ueberschrieben) an.

Offen:

- 2: Neuinstallations-Assistent im Plugin. Die CLI-Bausteine (`setup`,
  `snapshots --live`, `index refresh`, `items`, `packages diff`, `--from-home`)
  sind vorhanden.
- 3: Home-Remapping fuer Kopien und Item-Restores; Items gelten immer fuer das
  gebundene Home.

## Phase 6 (optional): Konsistenz und zweites Ziel

1. Btrfs-Snapshot-Backups (zuerst als Spike):
   - Read-only-Snapshots von `@` und `@home` an festem Pfad;
   - Archivpfade bleiben dank Borg-Slashdot-Hack unveraendert (in Borg 1.4.5 auf
     diesem Rechner vorhanden);
   - Ergebnis: crash-konsistente Browserprofile und SQLite-Dateien.
   - Zu klaeren: Files-Cache bei konstantem Snapshot-Pfad, `one_file_system`,
     Aufraeumen nach Absturz per Journal, Zusammenspiel mit Snapper.
2. Zweites Backup-Ziel fuer 3-2-1, z. B. eine lokale USB-Platte: eigenes Profil
   mit eigener Host-ID, eigenem Repository und eigenem Schluessel; keine geteilten
   Repositories.

### Stand

Offen: Phase 6 ist nicht begonnen.

## Bewusst nicht

- Automatische Paketinstallation als Root.
- Ganzes `~/.config` oder `shell.json` ungefragt ueberschreiben.
- `init`, `prune`, `compact`, Schluesselexport oder Timer-Aktivierung als
  Nebeneffekt eines Restores oder im Neuinstallations-Assistenten.
- Ausfuehrung von Desktop-Befehlen durch den Root-Broker.
- Ein erfolgreicher Mount oder eine Vorschau als Ersatz fuer eine Restore-Probe.

## Tests

- Item-Katalog: Entdeckung, Muster, die nur literale Pfade erzeugen,
  unvertrauenswuerdige Benutzerdefinitionen, geschuetzte Pfade.
- Rollback und Undo: Datei/Ordner, Typwechsel mit erhaltener Vorversion,
  Symlink-Eltern, Fehler mitten im Mehrpfad-Item, Journal-Recovery nach
  simuliertem Abbruch.
- Omarchy: Parsen des archivierten `shell.json` mit Groessenlimit und kaputtem
  JSON, Symlink-Plugin, fehlendes Linkziel, keine Ersetzung von `shell.json`.
- Broker-E2E mit Fake-Borg fuer alle neuen Aktionen und Fehlercodes.
- Versionen und Suche ueber v3-, v4- und v5-Indizes.
- Inventar und Audit mit Test-Doubles fuer `pacman`, `findmnt` und `/proc`.
- Recovery-Bundle mit Test-Schluesseln in einem frischen `tempfile`-Verzeichnis.
- Reale Borg-Tests nur mit Borg 1.4, frischem temporaeren Repository, ohne
  Netzwerk und ohne Root.

## Offene Entscheidungen

1. Item-Katalog im Boxup-Core statt im Plugin. Empfehlung: Core, damit CLI,
   Broker und SSH-Hosts dieselbe Validierung nutzen.
   Stand: entschieden und umgesetzt, Katalog im Core (`src/items/`).
2. Polkit fuer Restores: heute `auth_admin` bei jeder Aktion. Empfehlung:
   `auth_admin_keep` fuer Kopie und Vorschau, `auth_admin` fuer Ersetzen und Undo.
   Stand: anders entschieden. Restores sollen nie nach einem Passwort fragen;
   der Session-Broker `boxup-session` (`allow_active=yes`) erlaubt Kopie,
   Ersetzen, Vorschau, Items und Undo ohne Passwort, aber nur im eigenen Home und
   fuer eigene Dateien. Alles andere bleibt `auth_admin`.
3. Rollback-Aufbewahrung. Empfehlung: kein automatisches Loeschen; Groesse
   anzeigen und "Verwerfen" anbieten. Rollback-Ordner nicht vom Backup
   ausschliessen, weil sie Aenderungen seit dem letzten Backup enthalten koennen.
   Stand: kein automatisches Loeschen, Groesse und Verwerfen sind umgesetzt.
   Rollback-Ordner im Home werden mitgesichert, wenn das Home Quelle ist.
   Root-only Rollback-Ordner im Restore-Staging (`/var/lib/boxup-restore`,
   `.boxup-restore`) sind dagegen vom Backup ausgeschlossen; offen, ob das so
   bleiben soll.
4. Folgeaktionen automatisch oder nur vorgeschlagen. Empfehlung: Vorschlag mit
   Bestaetigung im Plugin.
   Stand: umgesetzt als Vorschlag; Boxup fuehrt nichts aus, die CLI fragt je
   Aktion, fuer das Plugin gilt die Sicherheitsregel in docs/QUICKSHELL.md.

## Empfohlene Reihenfolge

1. Phase 0 komplett (Konsolidierung, zwei Fehlerbehebungen, Broker-Tests).
2. Phase 1 (Ordner am Originalort, Rollback, Journal, Undo).
3. Aus Phase 2 nur `omarchy-plugin` als erster durchgehender Item-Typ inklusive
   Plugin-Oberflaeche.
4. Rest von Phase 2, dann Phase 3.
5. Phase 4, insbesondere Inventar, Quellen-Audit und Restore-Probe.
6. Phase 5, danach optional Phase 6.

Der erste Lieferblock ist damit "Ordner und Omarchy-Plugins zuruecksetzen und
rueckgaengig machen". Er liefert den groessten sichtbaren Nutzen und baut nur
auf bereits live validierten Restore-Pfaden auf.
