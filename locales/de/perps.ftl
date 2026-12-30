# Perps copy trading messages (pages/perps.html and scripts/pages/perps.js).

# Toolbar
perps-toolbar-wallet = API-Wallet
perps-toolbar-add = Neue Aufgabe

# Summary chips
perps-chip-network = Netzwerk
perps-network-mainnet = Mainnet
perps-network-testnet = Testnet
perps-chip-engine = Engine
perps-engine-running = Läuft
perps-engine-stopped = Gestoppt
perps-chip-tasks = Aufgaben
perps-chip-balance = Guthaben
perps-chip-free-margin = Freie Marge
perps-chip-account-mode = Kontomodus
perps-account-mode-unified = Unified / Portfolio
perps-account-mode-standard = Standard
perps-chip-positions = Offene Positionen
perps-chip-latency-p50 = Latenz p50
perps-chip-latency-p95 = Latenz p95

# Page notices
perps-load-failed = Perps-Daten konnten nicht geladen werden
perps-notice-disabled-title = Perps Copy-Trading ist ausgeschaltet
perps-notice-disabled-message = Gespeicherte Aufgaben werden aufgelistet, es wird aber nichts kopiert. Schalten Sie das Modul in der Konfiguration ein, um die Engine zu starten.
perps-notice-stopped-title = Die Engine läuft nicht
perps-notice-stopped-message = Gespeicherte Aufgaben werden aufgelistet, aber solange die Engine gestoppt ist, wird nichts kopiert.
perps-notice-guard-title = Der Markt-Stream ist unterbrochen
perps-notice-guard-message = Neue Trades werden erst wieder kopiert, wenn der Stream wieder verbunden ist.
perps-notice-account-title = Keine Kontoadresse konfiguriert
perps-notice-account-message = Paper-Aufgaben laufen ohne Konto. Live-Trading benötigt die Kontoadresse in der Konfiguration.

# Sections
perps-tasks-title = Copy-Aufgaben
perps-positions-title = Offene Positionen
perps-fills-title = Letzte Ausführungen

# Copy task table
perps-tasks-empty = Noch keine Copy-Aufgaben
perps-col-name = Name
perps-col-wallet = Wallet
perps-col-markets = Märkte
perps-col-margin = Marge
perps-col-leverage = Hebel
perps-col-min-size = Min. Größe
perps-col-slippage = Slippage
perps-col-mode = Modus
perps-col-status = Status
perps-col-open = Offen
perps-col-actions = Aktionen
perps-status-copying = Kopiert aktiv
perps-status-paused = Pausiert
perps-action-pause = Pausieren
perps-action-resume = Fortsetzen
perps-action-arm = Live scharfschalten
perps-action-disarm = Zurück zu Paper

# Open position table
perps-positions-empty = Keine offenen Positionen
perps-col-market = Markt
perps-col-side = Seite
perps-col-size = Größe
perps-col-entry = Einstieg
perps-col-mark = Marktkurs
perps-col-notional = Nominal
perps-col-pnl = GuV
perps-col-opened = Eröffnet
perps-side-long = Long
perps-side-short = Short
perps-action-close = Schließen

# Fill table
perps-fills-empty = Noch keine Ausführungen
perps-col-time = Zeit
perps-col-price = Preis
perps-col-fee = Gebühr
perps-col-realized = Realisierte GuV
perps-side-buy = Kauf
perps-side-sell = Verkauf

# Units and values
perps-unit-usdc = USDC
perps-unit-leverage = x
perps-leverage-value = { $value }x

# Task editor
perps-editor-title-add = Neue Copy-Aufgabe
perps-editor-title-edit = Copy-Aufgabe bearbeiten
perps-editor-sub = Nur BTC, ETH und SOL
perps-field-name = Name
perps-field-address = Wallet-Adresse
perps-field-address-hint = Die 0x-Adresse der Wallet, die kopiert werden soll.
perps-field-coins = Märkte
perps-field-coins-hint = Kommagetrennt, zum Beispiel BTC, ETH, SOL.
perps-field-margin = Marge pro Trade
perps-field-leverage = Max. Hebel
perps-field-min-size = Min. Quellgröße
perps-field-min-size-hint = Der kopierte Trade muss mindestens so groß sein.
perps-field-slippage = Einstiegs-Slippage
perps-field-close-slippage = Ausstiegs-Slippage
perps-editor-error-invalid = Füllen Sie alle Felder aus. Der Hebel muss eine ganze Zahl sein.

# Trading mode dialog
perps-mode-title = Trading-Modus
perps-mode-arm-warning = Live-Aufgaben platzieren echte Orders mit der gespeicherten API-Wallet. Es gibt keinen Stop-Loss und kein Tageslimit; eine Position wird geschlossen, wenn die kopierte Wallet sie schließt.
perps-mode-phrase-label = Geben Sie { $phrase } zur Bestätigung ein
perps-mode-arm = Live scharfschalten
perps-mode-disarm = Zurück zu Paper
perps-mode-disarm-text = Die Aufgabe kehrt zu Paper zurück. Live-Positionen bleiben offen, bis die kopierte Wallet sie schließt.
perps-mode-block-paused = Die Aufgabe ist pausiert. Setzen Sie sie zuerst fort.
perps-mode-block-open-positions = Die Aufgabe hat offene Positionen. Diese müssen zuerst geschlossen werden.
perps-mode-block-module-off = Das Perps-Modul ist ausgeschaltet.
perps-mode-block-account = Es ist keine Kontoadresse konfiguriert.
perps-mode-block-wallet = Es ist keine API-Wallet gespeichert.
perps-mode-block-status = Der Modulstatus ist unbekannt. Laden Sie die Seite neu und versuchen Sie es erneut.

# API wallet dialog
perps-wallet-title = API-Wallet
perps-wallet-sub = Handelt im Auftrag Ihres Kontos
perps-wallet-stored = Gespeicherte Wallet: { $address }
perps-wallet-missing = Es ist keine API-Wallet gespeichert.
perps-wallet-key-label = Privater Schlüssel
perps-wallet-key-hint = Der Schlüssel wird einmal gesendet und nie wieder angezeigt. Er wird auf diesem Gerät verschlüsselt gespeichert.
perps-wallet-key-missing = Geben Sie den privaten Schlüssel ein.
perps-wallet-locked = Eine Live-Aufgabe kopiert gerade. Pausieren Sie sie, bevor Sie die API-Wallet ändern.
perps-wallet-remove = Wallet entfernen
perps-wallet-remove-title = API-Wallet entfernen?
perps-wallet-remove-message = Live-Aufgaben können keine Orders mehr platzieren, bis eine neue API-Wallet gespeichert ist.

# Confirmations
perps-close-title = Diese Position schließen?
perps-close-message = Die { $side }-Position in { $coin } über { $size } wird zum Marktpreis geschlossen.
perps-close-confirm = Position schließen
perps-delete-title = Diese Aufgabe löschen?
perps-delete-message = { $name } wird mit ihren Einstellungen gelöscht.
perps-pause-title = Diese Aufgabe pausieren?
perps-pause-message = { $name } hat noch offene Positionen. Diese bleiben offen, bis die kopierte Wallet sie schließt.

# Toasts
perps-toast-task-created = Aufgabe erstellt
perps-toast-task-updated = Aufgabe aktualisiert
perps-toast-task-deleted = Aufgabe gelöscht
perps-toast-task-paused = Aufgabe pausiert
perps-toast-task-resumed = Aufgabe fortgesetzt
perps-toast-mode-live = Aufgabe für Live-Trading scharfgeschaltet
perps-toast-mode-paper = Aufgabe zurück im Paper-Modus
perps-toast-position-closed = Position geschlossen
perps-toast-position-close-pending = Schließen angefordert
perps-toast-wallet-stored = API-Wallet gespeichert
perps-toast-wallet-removed = API-Wallet entfernt
perps-toast-failed = Anfrage fehlgeschlagen
perps-warning-open-positions = Die Aufgabe hat noch offene Positionen.
perps-request-failed = Die Anfrage ist fehlgeschlagen.

# Dialog close buttons
perps-dialog-close =
    .aria-label = Schließen
