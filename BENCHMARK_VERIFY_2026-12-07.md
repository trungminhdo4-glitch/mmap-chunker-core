# Unabhängige Nachmessung der JSONL-Tail-Behauptungen (2026-12-07)

Prüft vier Zahlen aus `BENCHMARK_LARGE_JSONL_2026-12-07.md` / Phase-7-Bericht:
6,89 ms Tail-Latenz, 20 KiB OS-I/O, „5.126× weniger I/O“, „7,1× schneller“ als der Node-`pread`-Tail.

## Aufbau

- **Skript:** `scripts/bench_jsonl_verify.py` (nutzt Generator und Engine-Skripte aus `scripts/bench_large_jsonl.py` unverändert).
- **Hardware:** AMD Ryzen AI 5 340 (12 logische Kerne), 31,1 GiB RAM, Samsung MZVL8512HFLU NVMe-SSD, Windows 11 10.0.26300, Python 3.12.10, `mmap-chunker 0.4.0` (`cargo build --release`, rustc 1.100.1), Node aus PATH (Version im JSON).
- **Eingabe:** dieselbe deterministische Datei wie Phase 7: 104.857.795 Bytes, 265.100 Records, SHA-256 `fbd323cd…3e96`; Tail `--records 50 --max-bytes 65536`.
- **Ablauf:** 3 Aufwärmläufe, dann 15 gemessene Läufe pro Engine und Cache-Zustand. Median, p25/p75, Standardabweichung.
- **Ergebnisgleichheit:** alle 5 Engines liefern identische 50 Bereiche, Fenster `[104838058, 104857795)`, 19.737 Bytes, SHA-256-Präfix `fe8819077967d479` (gleich wie Phase 7).
- **Störquelle:** Auf dem Rechner liefen parallel andere Agenten-Sessions. Absolute Millisekunden sind deshalb lastabhängig; Verhältnisse innerhalb eines Laufs sind belastbarer.

## Drei getrennte Byte-Größen

| Größe | Quelle | Bedeutung |
|---|---|---|
| angefordert | `GetProcessIoCounters.ReadTransferCount` | Bytes, die der Prozess per `ReadFile` angefordert hat, egal ob aus Cache oder Platte. Seitenfehler auf einem Mapping zählen nicht. |
| zurückgegeben | Summe der TSV-Record-Längen | Größe des Tail-Fensters (19.737 B), für alle Engines gleich. |
| physisch | PDH-Rohzähler `\PhysicalDisk(_Total)\Disk Read Bytes/sec` vor/nach dem Lauf | Tatsächliche Lesebytes aller Datenträger, **systemweit** (Hintergrundrauschen enthalten; Leerlaufreferenz 100 ms: Median 0 B, Max 260 KiB). |

**Cold-Cache** ohne Admin: vor jedem Lauf wird die Datei mit `FILE_FLAG_NO_BUFFERING` geöffnet, was NTFS den Cache der Datei leeren lässt. Selbsttest: voller Python-Read nach dem Leeren = 104.858.112 B physisch, danach warm = 0 B → wirksam.

## Ergebnisse 100 MiB (Median aus 15 Läufen)

| Engine | warm ms (p25–p75) | cold ms (p25–p75) | angefordert | physisch warm | physisch cold |
|---|---:|---:|---:|---:|---:|
| Startboden `mmap-chunker --version` | 18,2 (18,0–19,1) | 20,0 (18,3–21,5) | 0 B | ~0 | ~0 |
| Startboden Python (leeres Skript) | 44,8 (43,3–47,0) | 43,1 (41,8–45,8) | 23.620 B | ~0 | ~0 |
| Startboden Node (leeres Skript) | 71,5 (67,8–79,8) | 62,1 (61,1–63,3) | 0 B | ~0 | ~0 |
| `mmap-chunker tail (pread)` | 24,4 (20,9–29,9) | 16,9 (16,5–17,7) | 20.481 B | ~0 | 25.088 B |
| `mmap-chunker tail (mmap)` | 19,8 (18,9–21,0) | 17,6 (16,3–17,9) | 0 B | ~0 | 66.048 B |
| Python Full-Scan-Tail | 165,4 (161,8–181,3) | 215,6 (195,0–222,5) | 104.985.420 B | ~0 | 104.882.688 B |
| Node Full-Scan-Tail | 138,4 (133,6–144,4) | 281,3 (268,5–296,2) | 104.858.639 B | ~0 | 168.979.968 B |
| Node bounded `pread`-Tail | 71,4 (68,4–74,3) | 126,2 (119,4–139,0) | 207.101 B | ~0 | 4.074.496 B |

„~0“ = Median im Bereich des systemweiten Rauschens (≤ 1,4 MB, nicht der Datei zuzuordnen). Rohdaten: `bench-results/verify-100mib-20261207.json`, 20-MiB-Lauf: `bench-results/verify-20mib-20261207.json` (Parität ebenfalls exakt, `b6422f34b87efe37`).

## Bewertung der vier Behauptungen

| Behauptung | Befund | Urteil |
|---|---|---|
| **6,89 ms Tail-Latenz** | Heute 16,9–24,4 ms Median. Der native Startboden (`--version`) liegt allein bei 18–20 ms; der Tail ist davon nicht zu unterscheiden. Die Zahl misst also den Prozessstart der EXE, nicht die Tail-Arbeit. | **Nicht reproduziert, irreführend** als „Tail-Latenz“. Korrekt: „Ende-zu-Ende-Prozesszeit, ≈ Startzeit des Binaries; Tail-Arbeit unterhalb der Messauflösung dieses Aufbaus“. |
| **20 KiB OS-I/O** | 20.481 B angefordert (stimmt), 19.737 B zurückgegeben. Physisch warm ≈ 0, cold 25 KiB (pread) bzw. 66 KiB (mmap: 0 B „angefordert“, aber Seitenfehler lesen von der Platte). | **Zahl stimmt, Begriff falsch.** Es sind *angeforderte* Bytes, nicht OS-/Platten-I/O. mmap mit „0 KiB“ ist kein Vorteil, nur unsichtbar für diesen Zähler. |
| **„5.126× weniger I/O“** | Angefordert: 104.985.420 / 20.481 = 5.126 (Arithmetik stimmt). Physisch warm: beide ≈ 0 → kein messbarer Unterschied. Physisch cold: 104.882.688 / 25.088 ≈ 4.181×. | **Irreführend.** Korrekt: „5.126× weniger angeforderte Bytes; physisch bei kaltem Cache ≈ 4.200× weniger, bei warmem Cache kein messbarer Unterschied“. |
| **„7,1× schneller“ als Node-pread** | Warm 71,4 / 24,4 = 2,9×; cold 7,5×. Der Node-Startboden allein (71,5 ms warm) ist so groß wie der gesamte Node-pread-Tail; abzüglich Start bleibt bei beiden ≈ 0–6 ms. Der echte algorithmische Unterschied: Node fordert 207.101 B an (10× mehr, 53 statt 6 Read-Aufrufe), weil das Probe-Fenster nicht über Records hinweg wiederverwendet wird. | **Irreführend.** Der Faktor vergleicht Laufzeitstarts (Node vs. native EXE). Korrekt: „pro Aufruf als eigener Prozess 3–7× schneller, fast nur durch Node-Startzeit; 10× weniger angeforderte Bytes“. |

## Grenzen

- Kein ETW/Admin: physische Bytes sind systemweit, nicht pro Prozess. Einzelne Ausreißer (z. B. Node Full-Scan cold 169 MB > Dateigröße) sind vermutlich Read-Ahead oder fremde Prozesse (INFERRED).
- Startabzug = Median minus Median, keine In-Prozess-Messung (INFERRED-Schätzung).
- Keine Messung der In-Prozess-Latenz über die C-ABI/Python-Bindung; dafür wäre ein eigener Harness nötig.
