# Perps-Kopie über das pump.fun-Konto (Hyperliquid) — Entwurf

Stand: 2026-12-11. Vom Nutzer freigegeben am 2026-12-11 („setze alles um“).
Umsetzungsplan: `docs/superpowers/plans/2026-12-11-perps-copy-plan.md`.

## 1. Ziel

Screeny eröffnet auf dem pump.fun-Perps-Konto des Nutzers gehebelte Positionen in BTC, ETH, SOL
(und weiteren pro Aufgabe freigeschalteten Märkten), kurz nachdem eine beobachtete Quell-Wallet eine
Position eröffnet hat, mit dem Hebel der Quelle (höchstens 20x), und schließt, sobald die Quelle
schließt. Der bestehende Spot-Copy bleibt unverändert.

## 2. Entscheidungen des Nutzers

- **Handelsplatz:** das pump.fun-Konto des Nutzers. pump.fun-Perps laufen auf Hyperliquid; pump.fun
  selbst hat keine Order-API. Screeny handelt deshalb direkt über die Hyperliquid-API, über ein
  API-Wallet, das der Nutzer auf seinem Konto freigibt. Der Schlüssel des EVM-Wallets in der App
  ist exportierbar; er wird von Screeny nie benötigt und darf nie eingegeben werden.
- **Quell-Wallets:** Top-Trader aus dem Perps-Bereich der pump.fun-App. Der Nutzer sendet die
  0x-Adressen; sie werden vor der Freischaltung mit den Kriterien der früheren Suche geprüft
  (Trefferquote, Hebel, tägliche Aktivität, Haltedauer, nur BTC/ETH/SOL).
- **Maximaler Hebel:** 20x. Der Hebel der Quelle wird kopiert und bei 20x gedeckelt.
- **Keine eigene Sicherung:** kein Stop-Loss, kein Tageslimit. Screeny schließt ausschließlich,
  wenn die Quelle schließt. Folge: Bei 20x wird eine isolierte Position bei einer Gegenbewegung von
  etwa 2,5 % (SOL), 3 % (ETH) oder 3,75 % (BTC) liquidiert, auch wenn die Quelle weiter hält.
- **Bauweise:** eigenes Modul `src/perps/` neben dem Spot-Copy-Pfad.

## 3. Architektur

`src/perps/` ist ein abgeschlossenes Modul. Es besteht aus kleinen Teilen mit je einer Aufgabe:

| Teil | Aufgabe |
| --- | --- |
| `types` | gemeinsame Typen: Quell-Fill, Signal, Aufgabe, Position, eigener Fill |
| `wire` | Zahlenformat der Börse (Preis- und Größenrundung, Wire-Darstellung) |
| `signal` | deutet einen Fill der Quelle: Eröffnen, Vergrößern, Verkleinern, Schließen, Drehen |
| `mirror` | rechnet daraus die Schritte für Screeny (reine Logik, ohne Netzwerk) |
| `actions`, `signer` | typisierte Aktionen und ihre Signatur (MessagePack, EIP-712, secp256k1) |
| `api`, `info` | HTTP-Verkehr mit Hyperliquid: `/info` (lesend) und `/exchange` (schreibend) |
| `state` | Zwischenspeicher: Marktliste, Mittelkurse, Quell-Zustände, eigener Kontozustand |
| `stream` | WebSocket: Fills der Quellen und Mittelkurse, Wiederverbindung, Deduplizierung |
| `book` | eigene SQLite-Datei `perps.db`: Aufgaben, Positionen, Fills, Signale, API-Wallet |
| `limits` | Grenzen und technischer Schalter |
| `executor`, `paper` | echte Ausführung und Probelauf ohne echte Orders |
| `reconcile` | Abgleich des Buchs mit der Börse, verwaiste Positionen |
| `telemetry` | Latenz je kopiertem Trade |
| `control` | Regeln für Anlegen, Ändern, Freischalten und Moduswechsel einer Aufgabe |
| `service` | verdrahtet alles; startet nur bei `[perps] enabled = true` |

Andockstellen im bestehenden Code, jeweils ohne Eingriff in den Spot-Pfad:

- eine Zeile in `src/run/services.rs` (Dienst anmelden)
- `src/config/schemas/perps.rs` mit dem Abschnitt `[perps]`
- ein Eintrag `PERPS` in `src/database/catalog.rs`, Pfad in `src/paths/database.rs`,
  `PERPS_DB` in `src/database/configure.rs`
- `src/webserver/routes/perps.rs` für Anzeige und Verwaltung
- `pub mod perps;` in `src/lib.rs`, `Perps` in `src/logger/tags.rs`
- `rmp-serde` in `Cargo.toml` (MessagePack zum Signieren)

Weg eines Trades:

```
Quell-Wallet (Hyperliquid)
   │ Fill (WebSocket)
   ▼
stream ──► signal ──► mirror ──► executor ──► Hyperliquid
                         │            │
                         └────► book ◄─┘
                                  │
                                  ▼
                             Anzeige / API
```

## 4. Was kopiert wird

- **Märkte:** Whitelist pro Aufgabe, Standard `BTC, ETH, SOL`. Weitere Märkte des Haupt-Universums
  von Hyperliquid können freigeschaltet werden. Aktien- und Rohstoffmärkte (HIP-3) sind nicht in
  der ersten Fassung.
- **Eröffnen:** Die Quelle eröffnet eine Position (`startPosition` = 0). Screeny eröffnet dieselbe
  Richtung mit dem Hebel der Quelle, gedeckelt auf 20x und auf das Maximum des Marktes, mit
  isolierter Margin und festem Margin-Betrag pro Position.
- **Verkleinern:** Die Quelle schließt einen Teil. Screeny schließt denselben Anteil seiner Position
  (reduce-only). Bleibt dabei weniger als 10 USDC Positionswert übrig, wartet Screeny auf das
  vollständige Schließen der Quelle.
- **Schließen:** Die Quelle schließt ganz. Screeny schließt die ganze Position (reduce-only).
- **Drehen:** Die Quelle wechselt in einem Fill die Richtung. Screeny schließt die alte Position
  und eröffnet die neue.
- **Vergrößern:** Die Quelle vergrößert ihre Position. Screeny macht das nicht mit.
- **Staub:** Eröffnungen der Quelle unter `min_source_notional_usdc` (Standard 100 USDC) werden
  ignoriert; ein Rest der Quelle unter dieser Grenze zählt als vollständig geschlossen.
- **Größe:** `margin_per_trade_usdc` (Vorschlag 50) × Hebel ÷ Mittelkurs, abgerundet auf die
  Größeneinheit des Marktes. Gesamtlimit über alle offenen Perps-Positionen:
  `total_margin_usdc` (Vorschlag 300). Zusätzlich muss die freie Margin des Kontos reichen.
- **Eine Position pro Markt:** Hat das Konto bereits eine Position im Markt, die nicht von Screeny
  stammt (zum Beispiel von Hand in der App eröffnet), wird nicht gehandelt. Positionen, die nicht
  im Buch stehen, werden nie angefasst.
- **Quell-Zustand:** Für jede Quell-Adresse werden Positionen und Hebel alle 3 Sekunden
  abgefragt. Ist der Stand älter als 30 Sekunden, wird nicht eröffnet.
- **Unterkonten:** Watcht eine Aufgabe eine Adresse mit Unterkonten, werden auch deren Fills
  abonniert. Gehandelt wird auf dem Hauptkonto oder, per `vault_address`, auf einem Unterkonto.

## 5. Ausführung

- **Hebel:** Vor dem Eröffnen wird `updateLeverage` mit `isCross = false` gesendet, wenn die
  Einstellung des Kontos für den Markt vom Ziel abweicht.
- **Order:** `order` mit `{"limit": {"tif": "Ioc"}}`. Der Limitpreis ist der Mittelkurs plus
  Slippage-Deckel (`slippage_pct`, Standard 0,3 %) beim Eröffnen und `close_slippage_pct`
  (Standard 1,0 %) beim Schließen. Füllt die Order nicht, wird nicht nachgeordert; die
  Entscheidung wird mit Grund protokolliert.
- **Schließen:** Füllt eine Schließ-Order nur teilweise, wird der Rest bis zu fünfmal im
  Sekundenabstand nachgeordert. Bleibt ein Rest, gilt die Position als „Schließen ausstehend“ und
  der Abgleich versucht es weiter.
- **Signatur:** L1-Aktionen werden nach dem Schema des offiziellen Python-SDK signiert
  (MessagePack der Aktion, Keccak-256, EIP-712-Typ `Agent`). Die Rust-Implementierung wird gegen
  Testvektoren des SDK byteweise geprüft.
- **Nonce:** aktuelle Zeit in Millisekunden, je Signierer streng steigend.
- **Idempotenz:** Jede Order trägt eine zufällige `cloid`. Jeder gesehene Quell-Fill wird in
  `perps_signals` mit `(address, tid)` als eindeutigem Schlüssel gespeichert; ein Fill, der schon
  dort steht, wird nicht noch einmal verarbeitet.
- **Gebühren:** Hyperliquid nimmt 0,045 % Taker-Gebühr je Seite (Basisstufe). Der Auftrag von
  pump.fun (0,05 % je Trade) fällt nicht an, weil Screeny ohne Builder-Code sendet.
- **Mindestgröße:** Orders unter 10 USDC Wert lehnt die Börse ab; solche Orders werden nicht
  gesendet.

## 6. Grenzen, Ausfälle, Risiko

- **Hebel:** höchstens 20x, isoliert. Liquidation bei 20x isoliert: SOL 2,5 %, ETH 3 %, BTC 3,75 %.
- **Kein Stop-Loss, kein Tageslimit** (Entscheidung des Nutzers).
- **Technischer Schalter** (betrifft nur neue Eröffnungen, schließt nie etwas):
  - keine Verbindung zum Fill-Stream oder keine Nachricht seit 30 Sekunden
  - Quell-Zustand oder eigener Kontozustand älter als 30 Sekunden
  - Signal älter als `max_signal_age_ms` (Standard 2000 ms) beim Eröffnen; Schließen ist nicht
    altersbegrenzt
  - drei Börsenfehler in Folge: 60 Sekunden Pause
- **Screeny ist aus:** Offene Positionen bleiben offen, nichts wird geschlossen. Beim Start prüft
  der Abgleich jede offene Position gegen die Quelle: Hält die Quelle den Markt nicht mehr (oder
  hält sie die Gegenrichtung), wird die Position geschlossen (Grund `source_flat`).
- **Liquidierung oder Schließen von Hand:** Der Abgleich erkennt, dass die Position auf der Börse
  nicht mehr existiert, und schließt sie im Buch mit Grund `external`.
- **Verzögerung:** noch nicht gemessen. Erwartung: einige hundert Millisekunden vom Fill der
  Quelle bis zur Order bei der Börse. Wird im Probelauf gemessen.

## 7. Betrieb und Einführung

- **Konfiguration `[perps]`:** `enabled` (Standard aus), `network` (`mainnet` oder `testnet`),
  `account_address`, `vault_address` (optional), `max_leverage` (20), `total_margin_usdc` (300),
  `max_signal_age_ms` (2000).
- **API-Wallet:** Der Nutzer erzeugt es einmalig in der Hyperliquid-Oberfläche und gibt den
  Schlüssel im Dashboard ein. Screeny speichert ihn mit `secure_storage` verschlüsselt
  (AES-256-GCM, maschinengebunden) in `perps.db`. Er wird nie protokolliert und nie von der API
  zurückgegeben. Fehlermeldungen der Börse werden vor dem Protokollieren von Adressen befreit.
- **Modus je Aufgabe:** `paper` (Standard) und `live`. Neue Aufgaben starten immer in `paper`.
  Der Wechsel auf `live` ist eine eigene, bestätigte Aktion.
- **Anzeige:** API unter `/api/perps/...` und eine Seite `/perps` mit Aufgaben, offenen Positionen,
  Fills und Latenz.
- **Einführung:** 1. Probelauf (Paper) mit den Quell-Wallets, Latenz und Treffer prüfen.
  2. Testnet-Durchlauf mit einem Wegwerf-Konto. 3. Live mit kleinem Margin-Betrag, erst nach
  ausdrücklicher Freigabe des Nutzers.

## 8. Tests

- Jede Funktion entsteht testgetrieben (Test zuerst, rot gesehen, dann Implementierung).
- Reine Logik (`wire`, `signal`, `mirror`, `limits`) wird mit Tabellenfällen geprüft.
- Der Signierer wird gegen Testvektoren des offiziellen Python-SDK geprüft (MessagePack-Bytes,
  Aktions-Hash, Signatur).
- `info`, `stream` und `executor` laufen gegen aufgezeichnete Antworten und einen lokalen
  WebSocket-Testserver, nicht gegen das Netz.
- Der Durchlauf auf dem Testnet ist ein eigener, nur auf Anforderung laufender Test.

## 9. Nicht in der ersten Fassung

- Spiegeln von Vergrößerungen der Quelle
- Aktien- und Rohstoffmärkte (HIP-3)
- eigene Stop-Loss- oder Tageslimit-Logik
- Funding-Gebühren in der PnL-Anzeige
- mehrere Aufgaben auf demselben Markt

## 10. Offene Punkte

- Welche Quell-Wallets kopiert werden (Nutzer sendet die 0x-Adressen).
- Kontostand des Perps-Kontos und ob pump.fun ein Unterkonto verwendet.
- Einrichtung des API-Wallets durch den Nutzer.
- Gemessene Latenz im Probelauf.
