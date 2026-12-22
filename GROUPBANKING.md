# Zweig `groupbanking`

Dies ist eine geänderte Fassung von [GiroCrab](https://github.com/GiroCrab/GiroCrab) (GPL-3.0). Sie ist der Kern
der App [GroupBanking](https://github.com/drdingens/GroupBanking) von bodhránlabs. Vielen Dank an Dr. Prinz und
alle Mitwirkenden von GiroCrab, auf deren Arbeit das alles aufbaut.

Fragen zu diesem Zweig gehören nicht zu GiroCrab, sondern in die Issues von GroupBanking.

Geändert seit Dezember 2026, alles in `girocrab-core`:

- Konnektoren für Stripe und SumUp, nur lesend
- PayPal (REST): Buchung netto, Gebühr und Art des Vorgangs im Zweck
- FinTS: Auswahl des Freigabe-Geräts, Empfängerprüfung aus dem Statusbericht, einzelne Konten auslassen
- Kredite: Raten aus einem anderen Konto, Sondertilgungen, frühere Zinssätze, Zinsen je Monat
- Import: weitere CSV-Exporte, besseres Erkennen schon vorhandener Buchungen
- PSD2-Sitzung auf ein weiteres eigenes Gerät übernehmen
- Kontoauszüge: Datum und Zuordnung der Dokumente

Was auch für andere nützlich ist, reichen wir bei GiroCrab als Issue oder Pull Request ein. Einiges davon ist dort
schon enthalten.
