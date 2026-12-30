# Perps Copy-Trading einrichten

Screeny kopiert die Perpetual-Positionen ausgewählter Wallets auf das eigene Konto bei
Hyperliquid (ein über pump.fun angelegtes Konto ist ein Hyperliquid-Konto). Kopiert werden
nur BTC, ETH und SOL, mit Hebel. Eine Position wird geschlossen, sobald die kopierte
Wallet sie schließt.

## Was kopiert wird

- **Öffnen:** gleiche Richtung, Hebel der Quelle, gedeckelt auf 20x, auf das Maximum des
  Marktes und auf den Wert „Max. Hebel" der Aufgabe. Isolierte Margin, feste Margin pro
  Position.
- **Verkleinern:** gleicher Anteil der Position, reduce-only.
- **Schließen:** die ganze Position, reduce-only, auch wenn das Signal alt ist.
- **Drehen (Long zu Short oder umgekehrt):** erst schließen, dann öffnen.
- **Vergrößern:** wird nicht kopiert.

Es gibt keinen Stop-Loss und kein Tageslimit.

## Voraussetzungen

- Ein Hyperliquid-Konto mit USDC-Einlage.
- Eine API-Wallet (Agent) dieses Kontos.
- Die 0x-Adresse des Kontos. Das ist nicht die Adresse der API-Wallet.

## 1. Konfiguration

In der `config.toml` im Datenverzeichnis von Screeny (dort, wo auch `perps.db` liegt),
Abschnitt `[perps]`:

| Feld | Standard | Bedeutung |
|---|---|---|
| `enabled` | `false` | Modul einschalten. Neustart nötig. |
| `network` | `"mainnet"` | `mainnet` oder `testnet`. Neustart nötig. |
| `account_address` | `""` | 0x-Adresse des Kontos. |
| `vault_address` | `""` | Optional: Sub-Account, auf dem gehandelt wird. Leer heißt Hauptkonto. |
| `max_leverage` | `20` | Obergrenze für alle Aufgaben (1 bis 20). |
| `total_margin_usdc` | `300.0` | Margin, die alle offenen Perps-Positionen zusammen höchstens binden dürfen (ab 10). |
| `max_signal_age_ms` | `2000` | Ältere Öffnungssignale werden nicht kopiert (500 bis 10000). |

`enabled`, `network`, `max_leverage`, `total_margin_usdc` und `max_signal_age_ms` lassen
sich auch in den Einstellungen im Abschnitt „Perps Copy" ändern. Die beiden Adressen
lassen sich nur in der Datei eintragen; die Perps-Seite zeigt sie verkürzt an. Nach einer
Änderung an `enabled` oder `network` Screeny neu starten.

## 2. API-Wallet

1. In Hyperliquid eine API-Wallet anlegen (Mainnet: `app.hyperliquid.xyz`, Testnet:
   `app.hyperliquid-testnet.xyz`). Der private Schlüssel wird nur einmal angezeigt.
2. In Screeny den Reiter „Perps" öffnen, „API-Wallet" wählen und den Schlüssel
   eintragen.

Der Schlüssel wird verschlüsselt in `perps.db` gespeichert, nie wieder angezeigt und
nicht protokolliert. „Wallet entfernen" löscht ihn.

Hinweise:

- Eine API-Wallet kann nur signieren. Kontodaten liest Screeny über die Kontoadresse.
- Solange eine Live-Aufgabe kopiert, muss sie pausiert werden, bevor die API-Wallet
  geändert wird.
- Wer in Hyperliquid eine neue unbenannte API-Wallet anlegt, macht die bisherige
  unbenannte unbrauchbar. Danach muss in Screeny der neue Schlüssel eingetragen werden.

## 3. Aufgaben anlegen

Reiter „Perps", „Neue Aufgabe":

| Feld | Grenzen | Standard |
|---|---|---|
| Name | höchstens 60 Zeichen; leer wird die gekürzte Adresse | |
| Wallet-Adresse | 0x-Adresse der Quelle; jede Adresse nur einmal | |
| Märkte | kommagetrennt; nur Hauptuniversum-Perpetuals | BTC, ETH, SOL |
| Marge pro Trade | 10 bis 100.000 USDC, höchstens `total_margin_usdc` | 50 |
| Max. Hebel | 1 bis 20, höchstens `max_leverage` | 20 |
| Min. Quellgröße | Positionen der Quelle unter diesem Wert werden nicht kopiert | 100 |
| Einstiegs-Slippage | bis 5 % | 0,3 % |
| Ausstiegs-Slippage | bis 10 % | 1 % |

Höchstens 20 Aufgaben. Mehrere Aufgaben dürfen dieselben Märkte beobachten. Je Markt und
Modus ist aber nur eine Position offen; sie gehört der Aufgabe, die sie eröffnet hat, und
wird nur durch Signale dieser Aufgabe reduziert, geschlossen oder gedreht.
Paper und Live führen getrennte Bücher. Neue Aufgaben sind immer im Paper-Modus.

## 4. Paper und Live

- **Paper:** Es werden keine Orders platziert. Die Seite zeigt, was kopiert würde.
- **Live scharfschalten:** „Live scharfschalten" wählen und den Satz
  `ARM LIVE PERPS COPY` eintippen. Voraussetzungen: Modul eingeschaltet, Kontoadresse
  eingetragen, API-Wallet gespeichert, Aufgabe nicht pausiert, keine offenen Positionen.
- **Zurück zu Paper:** ohne Bestätigungssatz. Voraussetzung ist nur, dass die Aufgabe
  nicht pausiert ist und keine offenen Positionen hat.
- **Pausieren:** hält neue Eröffnungen zurück. Offene Positionen werden nicht
  geschlossen.
- **Löschen:** nur ohne offene Positionen; eine Live-Aufgabe muss vorher pausiert
  werden.
- Solange Positionen offen sind, sind Wallet und Märkte der Aufgabe gesperrt.

## 5. Wann nichts eröffnet wird

Eröffnungen werden zurückgehalten, wenn

- der Fill-Stream getrennt oder länger als 30 Sekunden still ist,
- der Zustand der Quelle oder des eigenen Kontos fehlt oder älter als 30 Sekunden ist,
- die Börse dreimal in Folge einen Fehler meldet (Pause von 60 Sekunden),
- das Signal älter als `max_signal_age_ms` ist,
- die Position der Quelle unter der Min. Quellgröße liegt,
- die Order unter 10 USDC wäre,
- die gesamte Margin ausgeschöpft ist oder das Konto zu wenig freie Margin hat,
- in diesem Markt schon eine Position offen ist (auch die einer anderen Aufgabe) oder
  eine fremde Position steht,
- die Quelle ihre Position vergrößert.

Ein Schließen wird durch diese Regeln nie zurückgehalten: Eine Position, deren Quelle
den Markt nicht mehr hält, wird geschlossen.

## 6. Testnet

1. `network = "testnet"` setzen und Screeny neu starten.
2. Auf `app.hyperliquid-testnet.xyz` mit derselben Adresse wie im Mainnet das Guthaben
   abholen (`/drip`, 1.000 Mock-USDC). Das setzt eine Mainnet-Einzahlung dieser Adresse
   voraus.
3. Im Testnet eine eigene API-Wallet anlegen und in Screeny eintragen. Testnet- und
   Mainnet-API-Wallets sind getrennt.

Ohne Guthaben verweigert die Börse jede Aktion („Must deposit before performing
actions."), auch das Anlegen einer API-Wallet.

Der Testlauf liegt in `tests/perps_testnet.rs` und läuft nur auf Anforderung:

```
cargo nextest run --run-ignored ignored-only -E 'test(perps_testnet)' --success-output immediate
```

- `the_info_endpoints_answer` liest nur: Märkte, Preise, Kontozustand und Fills einer
  unbenutzten Adresse.
- `a_throwaway_account_is_refused_by_the_exchange` signiert mit einem Zufallsschlüssel,
  der sein eigenes Konto ist. Kein Geld, kein Konto des Nutzers. Der Test zeigt, dass
  die Anfragen die Börse erreichen; er zeigt nicht, dass die Signatur angenommen wird.
- `a_funded_account_opens_and_closes_a_position` handelt mit Mock-USDC. Er braucht die
  Umgebungsvariablen `SCREENY_PERPS_TESTNET_ACCOUNT` (Kontoadresse im Testnet) und
  `SCREENY_PERPS_TESTNET_AGENT_KEY` (Schlüssel der Testnet-API-Wallet) und wird ohne
  sie übersprungen. Er wählt einen Markt unter BTC, ETH und SOL, in dem das Konto
  keine Position hält, setzt 2x Hebel, eröffnet eine Long-Position über etwa 12 USDC,
  schließt sie und prüft Kontozustand und Fills. Schlägt das Schließen dreimal fehl,
  bleibt die Position offen und muss von Hand im Testnet geschlossen werden.

## 7. Grenzen

- Kein Stop-Loss, kein Tageslimit, keine automatische Sicherung.
- Höchstens 20x Hebel.
- Nur Märkte, die als Hauptuniversum-Perpetuals geführt werden; vorgesehen sind BTC,
  ETH und SOL.
- Die Kopie kommt nach dem Fill der Quelle. Bei Latenz oder Slippage kann der Einstieg
  schlechter sein als bei der Quelle.
